/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A thread that takes a URL and streams back the binary data.

use std::borrow::ToOwned;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::thread;

use cookie::Cookie;
use embedder_traits::GenericEmbedderProxy;
use hyper_serde::Serde;
use log::{debug, trace, warn};
use malloc_size_of_derive::MallocSizeOf;
use net_traits::blob_url_store::{BlobTokenCommunicator, UrlWithBlobClaim, parse_blob_url};
use net_traits::filemanager_thread::FileTokenCheck;
use net_traits::pub_domains::public_suffix_list_size_of;
use net_traits::request::{
    Destination, PreloadEntry, PreloadId, Referrer, RequestBuilder, RequestId, RequestMode,
};
use net_traits::response::{Response, ResponseInit};
use net_traits::{
    AsyncRuntime, CookieAsyncResponse, CookieContext, CookieData, CookieSource, CoreResourceMsg,
    CoreResourceThread, DiscardFetch, FetchChannels, FetchTaskTarget,
    NetworkError, ResourceFetchTiming, ResourceFetchTimingContainer, ResourceThreads,
    ResourceTimingType, SharedCookieVersion, WebSocketDomAction, WebSocketNetworkEvent,
};
use parking_lot::{Mutex, RwLock};
use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
use profile_traits::mem::{
    ProcessReports, ProfilerChan as MemProfilerChan, Report, ReportKind, ReportsChan,
    perform_memory_report,
};
use profile_traits::path;
use profile_traits::time::ProfilerChan;
use rustc_hash::FxHashMap;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{
    self, CallbackSetter, GenericReceiver, GenericReceiverSet, GenericSelectionResult,
};
use servo_base::id::CookieStoreId;
use servo_url::ServoUrl;
use tokio::sync::Mutex as TokioMutex;

use crate::async_runtime::{init_async_runtime, spawn_task};
use crate::connector::{
    CACertificates, CertificateErrorOverrideManager, PreconnectHandle,
    create_http_client_with_preconnect, create_private_http_client, create_tls_config,
};
use crate::cookie::{CookieRequestContext, SameSiteContext, ServoCookie};
use crate::cookie_storage::CookieStorage;
use crate::embedder::NetToEmbedderMsg;
use crate::fetch::cors_cache::CorsCache;
use crate::fetch::fetch_params::{FetchParams, SharedPreloadedResources};
use crate::fetch::methods::{
    AutoRequestBodyStreamCloser, CancellationListener, FetchContext,
    SharedInflightKeepAliveRecords, WebSocketChannel, fetch,
    transfers_request_body_stream_to_later_manual_redirect,
};
use crate::filemanager_thread::FileManager;
use crate::hsts::{self, HstsList};
use crate::http_cache::{HttpCache, HttpCacheAssignment};
use crate::http_loader::{HttpState, http_redirect_fetch};
use crate::protocols::ProtocolRegistry;
use crate::request_interceptor::{
    FastWebResourceDecision, RequestInterceptor, evaluate_fast_prefetch_request,
    evaluate_fast_warmup_url,
};
use crate::websocket_loader::create_handshake_request;

/// Load a file with CA certificate and produce a RootCertStore with the results.
fn load_root_cert_store_from_file(file_path: String) -> io::Result<Vec<CertificateDer<'static>>> {
    let mut pem = BufReader::new(File::open(file_path)?);

    let certs = CertificateDer::pem_reader_iter(&mut pem)
        .filter_map(|cert| {
            cert.inspect_err(|e| log::error!("Could not load certificate ({e}). Ignoring it."))
                .ok()
        })
        .collect();
    Ok(certs)
}

fn cookie_request_context_from_ipc(context: &CookieContext) -> CookieRequestContext {
    let same_site = if context.is_cross_site {
        SameSiteContext::CrossSite
    } else {
        SameSiteContext::Strict
    };
    CookieRequestContext {
        same_site,
        allow_set_same_site: !context.is_cross_site,
        partition_key: context.partition_key.clone(),
        enforce_partition: context.enforce_partition,
    }
}

/// Returns a tuple of (public, private) senders to the new threads.
#[expect(clippy::too_many_arguments)]
pub fn new_resource_threads(
    devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
    time_profiler_chan: ProfilerChan,
    mem_profiler_chan: MemProfilerChan,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    config_dir: Option<PathBuf>,
    certificate_path: Option<String>,
    ignore_certificate_errors: bool,
    protocols: Arc<ProtocolRegistry>,
) -> (ResourceThreads, ResourceThreads, Box<dyn AsyncRuntime>) {
    // Initialize the async runtime, and get a handle to it for use in clean shutdown.
    let async_runtime = init_async_runtime();

    let ca_certificates = certificate_path
        .and_then(|path| {
            Some(CACertificates::Override(
                load_root_cert_store_from_file(path).ok()?,
            ))
        })
        .unwrap_or_default();

    let public_cookie_version = SharedCookieVersion::new();
    let private_cookie_version = SharedCookieVersion::new();
    let (public_core, private_core) = new_core_resource_thread_with_cookie_versions(
        devtools_sender,
        time_profiler_chan,
        mem_profiler_chan,
        embedder_proxy,
        config_dir,
        ca_certificates,
        ignore_certificate_errors,
        protocols,
        public_cookie_version.clone(),
        private_cookie_version.clone(),
    );
    (
        ResourceThreads::new_with_cookie_version(public_core, public_cookie_version),
        ResourceThreads::new_with_cookie_version(private_core, private_cookie_version),
        async_runtime,
    )
}

/// Ensures an isolated container storage directory exists with restrictive `0o700` permissions
/// on Unix and rejects symlinks.
fn ensure_container_dir_secure(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::fs::{DirBuilder, Permissions};
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        if let Some(parent) = dir.parent() &&
            !parent.as_os_str().is_empty()
        {
            match std::fs::symlink_metadata(parent) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "container parent directory must be a real directory and not a symlink",
                        ));
                    }
                },
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)?;
                },
                Err(err) => return Err(err),
            }
        }

        match std::fs::symlink_metadata(dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "container directory must be a real directory and not a symlink",
                    ));
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            },
            Err(err) => return Err(err),
        }

        let meta = std::fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "container directory must be a real directory and not a symlink",
            ));
        }
        std::fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

/// Creates an isolated [`ResourceThreads`] instance for a Rovelo Multi-Account Container,
/// reusing the existing shared async runtime (never calling `init_async_runtime()` again)
/// and partitioning `cookie_jar.json`, `auth_cache.json`, `hsts_list.json`, and `DiskCache`
/// inside `container_dir` (`<config_dir>/containers/<container_id>/`).
#[expect(clippy::too_many_arguments)]
pub fn new_container_resource_threads(
    devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
    time_profiler_chan: ProfilerChan,
    mem_profiler_chan: MemProfilerChan,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    container_dir: Option<PathBuf>,
    certificate_path: Option<String>,
    ignore_certificate_errors: bool,
    protocols: Arc<ProtocolRegistry>,
    label: &str,
) -> ResourceThreads {
    let ca_certificates = certificate_path
        .and_then(|path| {
            Some(CACertificates::Override(
                load_root_cert_store_from_file(path).ok()?,
            ))
        })
        .unwrap_or_default();

    let cookie_version = SharedCookieVersion::new();
    let (container_setup_chan, container_setup_port) = generic_channel::channel().unwrap();
    let (report_chan, report_port) = generic_channel::channel().unwrap();
    let (revoke_sender, revoke_receiver) = generic_channel::channel().unwrap();
    let (refresh_sender, refresh_receiver) = generic_channel::channel().unwrap();

    let blob_token_communicator = Arc::new(Mutex::new(BlobTokenCommunicator {
        revoke_sender,
        refresh_token_sender: refresh_sender,
    }));
    let label_owned = label.to_owned();
    let cookie_version_for_thread = cookie_version.clone();
    thread::Builder::new()
        .name(format!("ResourceManager-c-{label_owned}"))
        .spawn(move || {
            let resource_manager = CoreResourceManager::new(
                devtools_sender,
                time_profiler_chan,
                embedder_proxy.clone(),
                ca_certificates.clone(),
                ignore_certificate_errors,
                blob_token_communicator,
            );

            let mut channel_manager = ResourceChannelManager {
                resource_manager,
                config_dir: container_dir,
                ca_certificates,
                ignore_certificate_errors,
                cancellation_listeners: Default::default(),
            };

            let reporter_name = format!("network-cache-reporter-container-{label_owned}");
            mem_profiler_chan.run_with_memory_reporting(
                || {
                    channel_manager.start_container(
                        container_setup_port,
                        report_port,
                        revoke_receiver,
                        refresh_receiver,
                        protocols,
                        embedder_proxy,
                        cookie_version_for_thread,
                        &label_owned,
                    )
                },
                reporter_name,
                report_chan,
                CoreResourceMsg::CollectMemoryReport,
            );
        })
        .expect("Container resource thread spawning failed");

    ResourceThreads::new_with_cookie_version(container_setup_chan, cookie_version)
}

/// Create a CoreResourceThread
#[expect(clippy::too_many_arguments)]
pub fn new_core_resource_thread(
    devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
    time_profiler_chan: ProfilerChan,
    mem_profiler_chan: MemProfilerChan,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    config_dir: Option<PathBuf>,
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    protocols: Arc<ProtocolRegistry>,
) -> (CoreResourceThread, CoreResourceThread) {
    new_core_resource_thread_with_cookie_versions(
        devtools_sender,
        time_profiler_chan,
        mem_profiler_chan,
        embedder_proxy,
        config_dir,
        ca_certificates,
        ignore_certificate_errors,
        protocols,
        SharedCookieVersion::new(),
        SharedCookieVersion::new(),
    )
}

#[expect(clippy::too_many_arguments)]
pub fn new_core_resource_thread_with_cookie_versions(
    devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
    time_profiler_chan: ProfilerChan,
    mem_profiler_chan: MemProfilerChan,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    config_dir: Option<PathBuf>,
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    protocols: Arc<ProtocolRegistry>,
    public_cookie_version: SharedCookieVersion,
    private_cookie_version: SharedCookieVersion,
) -> (CoreResourceThread, CoreResourceThread) {
    let (public_setup_chan, public_setup_port) = generic_channel::channel().unwrap();
    let (private_setup_chan, private_setup_port) = generic_channel::channel().unwrap();
    let (report_chan, report_port) = generic_channel::channel().unwrap();
    let (revoke_sender, revoke_receiver) = generic_channel::channel().unwrap();
    let (refresh_sender, refresh_receiver) = generic_channel::channel().unwrap();

    let blob_token_communicator = Arc::new(Mutex::new(BlobTokenCommunicator {
        revoke_sender,
        refresh_token_sender: refresh_sender,
    }));
    thread::Builder::new()
        .name("ResourceManager".to_owned())
        .spawn(move || {
            let resource_manager = CoreResourceManager::new(
                devtools_sender,
                time_profiler_chan,
                embedder_proxy.clone(),
                ca_certificates.clone(),
                ignore_certificate_errors,
                blob_token_communicator,
            );

            let mut channel_manager = ResourceChannelManager {
                resource_manager,
                config_dir,
                ca_certificates,
                ignore_certificate_errors,
                cancellation_listeners: Default::default(),
            };

            mem_profiler_chan.run_with_memory_reporting(
                || {
                    channel_manager.start(
                        public_setup_port,
                        private_setup_port,
                        report_port,
                        revoke_receiver,
                        refresh_receiver,
                        protocols,
                        embedder_proxy,
                        public_cookie_version,
                        private_cookie_version,
                    )
                },
                String::from("network-cache-reporter"),
                report_chan,
                CoreResourceMsg::CollectMemoryReport,
            );
        })
        .expect("Thread spawning failed");
    (public_setup_chan, private_setup_chan)
}

struct ResourceChannelManager {
    resource_manager: CoreResourceManager,
    config_dir: Option<PathBuf>,
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    cancellation_listeners: FxHashMap<RequestId, Weak<CancellationListener>>,
}

/// This returns a tuple `(public_http_state, private_http_state, public_preconnect)`.
fn create_http_states(
    config_dir: Option<&Path>,
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    public_cookie_version: SharedCookieVersion,
    private_cookie_version: SharedCookieVersion,
) -> (Arc<HttpState>, Arc<HttpState>, PreconnectHandle) {
    let mut hsts_list = HstsList::default();
    let mut auth_cache = AuthCache::default();
    let mut cookie_jar = CookieStorage::new(150);
    if let Some(config_dir) = config_dir {
        servo_base::read_json_from_file(&mut auth_cache, config_dir, "auth_cache.json");
        servo_base::read_json_from_file(&mut hsts_list, config_dir, "hsts_list.json");
        servo_base::read_json_from_file(&mut cookie_jar, config_dir, "cookie_jar.json");
        if cookie_jar.remove_oversized_cookies() {
            servo_base::write_json_to_file(&cookie_jar, config_dir, "cookie_jar.json");
        }
    }

    let override_manager = CertificateErrorOverrideManager::new();
    let (public_client, public_preconnect) = create_http_client_with_preconnect(create_tls_config(
        ca_certificates.clone(),
        ignore_certificate_errors,
        override_manager.clone(),
    ));
    let http_state = HttpState {
        hsts_list: RwLock::new(hsts_list),
        cookie_jar: RwLock::new(cookie_jar),
        cookie_version: public_cookie_version,
        auth_cache: RwLock::new(auth_cache),
        cors_cache: RwLock::new(CorsCache::default()),
        history_states: RwLock::new(FxHashMap::default()),
        http_cache: HttpCache::new(HttpCacheAssignment::Public),
        client: public_client,
        override_manager,
        embedder_proxy: embedder_proxy.clone(),
        host_gates: Default::default(),
        config_dir: config_dir.map(Path::to_path_buf),
        cookie_persist_scheduled: Default::default(),
        persist_disabled: Default::default(),
        cookie_listeners: Default::default(),
        sw_managers: Default::default(),
    };

    let override_manager = CertificateErrorOverrideManager::new();
    let private_http_state = HttpState {
        hsts_list: RwLock::new(HstsList::default()),
        cookie_jar: RwLock::new(CookieStorage::new(150)),
        cookie_version: private_cookie_version,
        auth_cache: RwLock::new(AuthCache::default()),
        cors_cache: RwLock::new(CorsCache::default()),
        history_states: RwLock::new(FxHashMap::default()),
        http_cache: HttpCache::new(HttpCacheAssignment::Private),
        client: create_private_http_client(create_tls_config(
            ca_certificates,
            ignore_certificate_errors,
            override_manager.clone(),
        )),
        override_manager,
        embedder_proxy,
        host_gates: Default::default(),
        config_dir: None,
        cookie_persist_scheduled: Default::default(),
        persist_disabled: Default::default(),
        cookie_listeners: Default::default(),
        sw_managers: Default::default(),
    };

    (Arc::new(http_state), Arc::new(private_http_state), public_preconnect)
}

/// Creates a single isolated [`HttpState`] backed by `container_dir` (if persistent).
fn create_container_http_state(
    container_dir: Option<&Path>,
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    cookie_version: SharedCookieVersion,
) -> (Arc<HttpState>, PreconnectHandle) {
    let mut hsts_list = HstsList::default();
    let mut auth_cache = AuthCache::default();
    let mut cookie_jar = CookieStorage::new(150);
    let effective_dir = container_dir.and_then(|dir| match ensure_container_dir_secure(dir) {
        Ok(()) => Some(dir),
        Err(err) => {
            warn!(
                "Failed to prepare isolated container directory {}: {err}",
                dir.display()
            );
            None
        },
    });
    if let Some(dir) = effective_dir {
        servo_base::read_json_from_file(&mut auth_cache, dir, "auth_cache.json");
        servo_base::read_json_from_file(&mut hsts_list, dir, "hsts_list.json");
        servo_base::read_json_from_file(&mut cookie_jar, dir, "cookie_jar.json");
        if cookie_jar.remove_oversized_cookies() {
            servo_base::write_json_to_file(&cookie_jar, dir, "cookie_jar.json");
        }
    }

    let override_manager = CertificateErrorOverrideManager::new();
    let (client, preconnect) = create_http_client_with_preconnect(create_tls_config(
        ca_certificates,
        ignore_certificate_errors,
        override_manager.clone(),
    ));
    let http_state = HttpState {
        hsts_list: RwLock::new(hsts_list),
        cookie_jar: RwLock::new(cookie_jar),
        cookie_version,
        auth_cache: RwLock::new(auth_cache),
        cors_cache: RwLock::new(CorsCache::default()),
        history_states: RwLock::new(FxHashMap::default()),
        http_cache: HttpCache::new_with_config_dir(HttpCacheAssignment::Public, effective_dir),
        client,
        override_manager,
        embedder_proxy,
        host_gates: Default::default(),
        config_dir: effective_dir.map(Path::to_path_buf),
        cookie_persist_scheduled: Default::default(),
        persist_disabled: Default::default(),
        cookie_listeners: Default::default(),
        sw_managers: Default::default(),
    };

    (Arc::new(http_state), preconnect)
}

impl ResourceChannelManager {
    #[expect(clippy::too_many_arguments)]
    fn start(
        &mut self,
        public_receiver: GenericReceiver<CoreResourceMsg>,
        private_receiver: GenericReceiver<CoreResourceMsg>,
        memory_reporter: GenericReceiver<CoreResourceMsg>,
        revoke_receiver: GenericReceiver<CoreResourceMsg>,
        refresh_receiver: GenericReceiver<CoreResourceMsg>,
        protocols: Arc<ProtocolRegistry>,
        embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
        public_cookie_version: SharedCookieVersion,
        private_cookie_version: SharedCookieVersion,
    ) {
        let (public_http_state, private_http_state, public_preconnect) = create_http_states(
            self.config_dir.as_deref(),
            self.ca_certificates.clone(),
            self.ignore_certificate_errors,
            embedder_proxy,
            public_cookie_version,
            private_cookie_version,
        );

        let mut rx_set = GenericReceiverSet::new();
        let private_id = rx_set.add(private_receiver);
        let public_id = rx_set.add(public_receiver);
        let reporter_id = rx_set.add(memory_reporter);
        let revoker_id = rx_set.add(revoke_receiver);
        let refresh_id = rx_set.add(refresh_receiver);
        let mut selector = rx_set.selector();

        loop {
            for received in selector.select().into_iter() {
                // Handles case where profiler thread shuts down before resource thread.
                match received {
                    GenericSelectionResult::ChannelClosed(_) => continue,
                    GenericSelectionResult::Error(error) => {
                        log::error!("Found selection error: {error}")
                    },
                    GenericSelectionResult::MessageReceived(id, msg) => {
                        if id == revoker_id {
                            let CoreResourceMsg::RevokeTokenForFile(revocation_request) = msg
                            else {
                                log::error!("Blob revocation channel received unexpected message");
                                continue;
                            };
                            self.resource_manager.filemanager.invalidate_token(
                                &FileTokenCheck::Required(revocation_request.token),
                                &revocation_request.blob_id,
                            )
                        } else if id == refresh_id {
                            let CoreResourceMsg::RefreshTokenForFile(refresh_request) = msg else {
                                log::error!("Blob revocation channel received unexpected message");
                                continue;
                            };

                            let FileTokenCheck::Required(refreshed_token) = self
                                .resource_manager
                                .filemanager
                                .get_token_for_file(&refresh_request.blob_id, true)
                            else {
                                unreachable!();
                            };
                            let _ = refresh_request.new_token_sender.send(refreshed_token);
                        } else if id == reporter_id {
                            if let CoreResourceMsg::CollectMemoryReport(report_chan) = msg {
                                self.process_report(
                                    report_chan,
                                    &public_http_state,
                                    &private_http_state,
                                );
                                continue;
                            } else {
                                log::error!("memory reporter should only send CollectMemoryReport");
                            }
                        } else {
                            let is_private = id == private_id;
                            let (group, preconnect) = if is_private {
                                (&private_http_state, None)
                            } else {
                                assert_eq!(id, public_id);
                                (&public_http_state, Some(&public_preconnect))
                            };
                            if !self.process_msg(
                                msg,
                                group,
                                is_private,
                                preconnect,
                                Arc::clone(&protocols),
                            ) {
                                return;
                            }
                        }
                    },
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn start_container(
        &mut self,
        container_receiver: GenericReceiver<CoreResourceMsg>,
        memory_reporter: GenericReceiver<CoreResourceMsg>,
        revoke_receiver: GenericReceiver<CoreResourceMsg>,
        refresh_receiver: GenericReceiver<CoreResourceMsg>,
        protocols: Arc<ProtocolRegistry>,
        embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
        cookie_version: SharedCookieVersion,
        label: &str,
    ) {
        let (container_http_state, container_preconnect) = create_container_http_state(
            self.config_dir.as_deref(),
            self.ca_certificates.clone(),
            self.ignore_certificate_errors,
            embedder_proxy,
            cookie_version,
        );
        self.config_dir = container_http_state.config_dir.clone();

        let mut rx_set = GenericReceiverSet::new();
        let container_id = rx_set.add(container_receiver);
        let reporter_id = rx_set.add(memory_reporter);
        let revoker_id = rx_set.add(revoke_receiver);
        let refresh_id = rx_set.add(refresh_receiver);
        let mut selector = rx_set.selector();
        let report_prefix = format!("container-{label}");

        loop {
            for received in selector.select().into_iter() {
                match received {
                    GenericSelectionResult::ChannelClosed(_) => continue,
                    GenericSelectionResult::Error(error) => {
                        log::error!("Found container selection error: {error}")
                    },
                    GenericSelectionResult::MessageReceived(id, msg) => {
                        if id == revoker_id {
                            let CoreResourceMsg::RevokeTokenForFile(revocation_request) = msg
                            else {
                                log::error!("Blob revocation channel received unexpected message");
                                continue;
                            };
                            self.resource_manager.filemanager.invalidate_token(
                                &FileTokenCheck::Required(revocation_request.token),
                                &revocation_request.blob_id,
                            )
                        } else if id == refresh_id {
                            let CoreResourceMsg::RefreshTokenForFile(refresh_request) = msg else {
                                log::error!("Blob revocation channel received unexpected message");
                                continue;
                            };
                            let FileTokenCheck::Required(refreshed_token) = self
                                .resource_manager
                                .filemanager
                                .get_token_for_file(&refresh_request.blob_id, true)
                            else {
                                unreachable!();
                            };
                            let _ = refresh_request.new_token_sender.send(refreshed_token);
                        } else if id == reporter_id {
                            if let CoreResourceMsg::CollectMemoryReport(report_chan) = msg {
                                perform_memory_report(|ops| {
                                    let reports =
                                        container_http_state.memory_reports(&report_prefix, ops);
                                    report_chan.send(ProcessReports::new(reports));
                                });
                                continue;
                            } else {
                                log::error!("memory reporter should only send CollectMemoryReport");
                            }
                        } else {
                            assert_eq!(id, container_id);
                            if !self.process_msg(
                                msg,
                                &container_http_state,
                                false,
                                Some(&container_preconnect),
                                Arc::clone(&protocols),
                            ) {
                                return;
                            }
                        }
                    },
                }
            }
        }
    }

    fn process_report(
        &mut self,
        msg: ReportsChan,
        public_http_state: &Arc<HttpState>,
        private_http_state: &Arc<HttpState>,
    ) {
        perform_memory_report(|ops| {
            let mut reports = public_http_state.memory_reports("public", ops);
            reports.extend(private_http_state.memory_reports("private", ops));
            reports.extend(vec![
                Report {
                    path: path!["hsts-preload-list"],
                    kind: ReportKind::ExplicitJemallocHeapSize,
                    size: hsts::hsts_preload_size_of(ops),
                },
                Report {
                    path: path!["public-suffix-list"],
                    kind: ReportKind::ExplicitJemallocHeapSize,
                    size: public_suffix_list_size_of(ops),
                },
            ]);
            msg.send(ProcessReports::new(reports));
        })
    }

    fn cancellation_listener(&self, request_id: RequestId) -> Option<Arc<CancellationListener>> {
        self.cancellation_listeners
            .get(&request_id)
            .and_then(Weak::upgrade)
    }

    fn get_or_create_cancellation_listener(
        &mut self,
        request_id: RequestId,
    ) -> Arc<CancellationListener> {
        if let Some(listener) = self.cancellation_listener(request_id) {
            return listener;
        }

        // Clear away any cancellation listeners that are no longer valid.
        self.cancellation_listeners
            .retain(|_, listener| listener.strong_count() > 0);

        let cancellation_listener = Arc::new(Default::default());
        self.cancellation_listeners
            .insert(request_id, Arc::downgrade(&cancellation_listener));
        cancellation_listener
    }

    fn send_cookie_response(
        &self,
        http_state: &Arc<HttpState>,
        store_id: CookieStoreId,
        data: CookieData,
    ) {
        let listeners = http_state.cookie_listeners.read();
        let Some((_, sender)) = listeners.get(&store_id) else {
            warn!(
                "Async cookie request made for store id that is non-existent {:?}",
                store_id
            );
            return;
        };
        let res = sender.send(CookieAsyncResponse { data });
        if res.is_err() {
            warn!("Unable to send cookie response to script thread");
        }
    }

    /// Returns false if the thread should exit.
    fn process_msg(
        &mut self,
        msg: CoreResourceMsg,
        http_state: &Arc<HttpState>,
        is_private: bool,
        public_preconnect: Option<&PreconnectHandle>,
        protocols: Arc<ProtocolRegistry>,
    ) -> bool {
        match msg {
            CoreResourceMsg::Fetch(request_builder, channels) => match channels {
                FetchChannels::ResponseMsg(sender) => {
                    let cancellation_listener =
                        self.get_or_create_cancellation_listener(request_builder.id);
                    self.resource_manager.fetch(
                        request_builder,
                        None,
                        sender,
                        http_state,
                        cancellation_listener,
                        protocols,
                    );
                },
                FetchChannels::WebSocket {
                    event_sender,
                    action_receiver,
                } => {
                    let cancellation_listener =
                        self.get_or_create_cancellation_listener(request_builder.id);

                    self.resource_manager.websocket_connect(
                        request_builder,
                        event_sender,
                        action_receiver,
                        http_state,
                        cancellation_listener,
                        protocols,
                    )
                },
                FetchChannels::Prefetch => {
                    // Drop ad/tracker speculative prefetches via `FAST_WEB_RESOURCE_FILTER`
                    // before spawning a Tokio task or queueing on `PriorityHostGate`.
                    match evaluate_fast_prefetch_request(&request_builder) {
                        Some(FastWebResourceDecision::Cancel) |
                        Some(FastWebResourceDecision::RedirectSynthetic { .. }) => {
                            return true;
                        },
                        Some(FastWebResourceDecision::RewriteUrl(rewritten)) => {
                            let mut rewritten_builder = request_builder;
                            rewritten_builder.url =
                                UrlWithBlobClaim::from_url_without_having_claimed_blob(rewritten);
                            self.resource_manager.fetch(
                                rewritten_builder,
                                None,
                                DiscardFetch,
                                http_state,
                                Arc::new(Default::default()),
                                protocols,
                            );
                        },
                        Some(FastWebResourceDecision::Allow) |
                        Some(FastWebResourceDecision::DelegateToEmbedder) |
                        None => self.resource_manager.fetch(
                            request_builder,
                            None,
                            DiscardFetch,
                            http_state,
                            Arc::new(Default::default()),
                            protocols,
                        ),
                    }
                },
            },
            CoreResourceMsg::Cancel(request_ids) => {
                for cancellation_listener in request_ids
                    .into_iter()
                    .filter_map(|request_id| self.cancellation_listener(request_id))
                {
                    cancellation_listener.cancel();
                }
            },
            CoreResourceMsg::CancelWithReason(request_id, reason) => {
                if let Some(cancellation_listener) = self.cancellation_listener(request_id) {
                    cancellation_listener.cancel_with_reason(reason);
                }
            },
            CoreResourceMsg::DeleteCookiesForSites(sites, sender) => {
                http_state
                    .cookie_jar
                    .write()
                    .delete_cookies_for_sites(&sites);
                http_state.cookie_version.bump();
                http_state.persist_cookie_jar_now();
                let _ = sender.send(());
            },
            CoreResourceMsg::DeleteSessionCookies(sender) => {
                http_state.cookie_jar.write().clear_session_cookies();
                http_state.cookie_version.bump();
                http_state.persist_cookie_jar_now();
                let _ = sender.send(());
            },
            CoreResourceMsg::DeleteCookies(request, sender) => {
                http_state
                    .cookie_jar
                    .write()
                    .clear_storage(request.as_ref());
                http_state.cookie_version.bump();
                http_state.persist_cookie_jar_now();
                if let Some(sender) = sender {
                    let _ = sender.send(());
                }
                return true;
            },
            CoreResourceMsg::DeleteCookie(request, name) => {
                http_state
                    .cookie_jar
                    .write()
                    .delete_cookie_with_name(&request, name);
                http_state.cookie_version.bump();
                http_state.schedule_cookie_jar_persist();
                return true;
            },
            CoreResourceMsg::DeleteCookieAsync(cookie_store_id, url, name) => {
                let deleted = http_state
                    .cookie_jar
                    .write()
                    .delete_cookie_with_name_for_source(&url, name, CookieSource::NonHTTP);
                http_state.cookie_version.bump();
                http_state.schedule_cookie_jar_persist();
                http_state.notify_cookie_change(crate::cookie_storage::CookiePushChange {
                    changed: Vec::new(),
                    deleted,
                });
                self.send_cookie_response(
                    http_state,
                    cookie_store_id,
                    CookieData::Delete(Ok(())),
                );
            },
            CoreResourceMsg::FetchRedirect(request_builder, res_init, sender) => {
                let cancellation_listener =
                    self.get_or_create_cancellation_listener(request_builder.id);
                self.resource_manager.fetch(
                    request_builder,
                    Some(res_init),
                    sender,
                    http_state,
                    cancellation_listener,
                    protocols,
                )
            },
            CoreResourceMsg::WarmupOrigin {
                webview_id,
                url,
                preconnect,
            } => {
                if is_private {
                    return true;
                }
                let Some(preconnect_handle) = public_preconnect.cloned() else {
                    return true;
                };
                let scheme = url.scheme();
                if url.host_str().is_none_or(str::is_empty) {
                    return true;
                }
                if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
                    return true;
                }
                match evaluate_fast_warmup_url(webview_id, &url) {
                    Some(FastWebResourceDecision::Cancel) |
                    Some(FastWebResourceDecision::RedirectSynthetic { .. }) => {
                        return true;
                    },
                    Some(FastWebResourceDecision::Allow) => {
                        spawn_task(async move {
                            preconnect_handle.warmup_origin(&url, preconnect).await;
                        });
                        return true;
                    },
                    Some(FastWebResourceDecision::RewriteUrl(rewritten)) => {
                        let warmup_url = if rewritten.host_str().is_some_and(|h| !h.is_empty()) &&
                            matches!(rewritten.scheme(), "http" | "https")
                        {
                            rewritten
                        } else {
                            url
                        };
                        spawn_task(async move {
                            preconnect_handle
                                .warmup_origin(&warmup_url, preconnect)
                                .await;
                        });
                        return true;
                    },
                    Some(FastWebResourceDecision::DelegateToEmbedder) | None => {},
                }
                let interceptor = self.resource_manager.request_interceptor.clone();
                spawn_task(async move {
                    let mut req = RequestBuilder::new(
                        webview_id,
                        UrlWithBlobClaim::from_url_without_having_claimed_blob(url.clone()),
                        Referrer::NoReferrer,
                    )
                    .destination(Destination::None)
                    .build();
                    let mut override_response = None;
                    let timing = ResourceFetchTimingContainer::from(ResourceFetchTiming::new(
                        ResourceTimingType::Resource,
                    ));
                    interceptor
                        .intercept_request_delegated(&mut req, &mut override_response, &timing)
                        .await;
                    if let Some(resp) = override_response &&
                        resp.is_network_error()
                    {
                        return;
                    }
                    let final_url = req.current_url();
                    preconnect_handle.warmup_origin(&final_url, preconnect).await;
                });
            },
            CoreResourceMsg::SetCookieForUrl(request, cookie, source, sender) => {
                self.resource_manager.set_cookie_for_url(
                    &request,
                    cookie.into_inner().to_owned(),
                    source,
                    http_state,
                );
                http_state.schedule_cookie_jar_persist();
                if let Some(sender) = sender {
                    let _ = sender.send(());
                }
            },
            CoreResourceMsg::SetCookiesForUrl(request, cookies, source) => {
                for cookie in cookies {
                    self.resource_manager.set_cookie_for_url(
                        &request,
                        cookie.into_inner(),
                        source,
                        http_state,
                    );
                }
                http_state.schedule_cookie_jar_persist();
            },
            CoreResourceMsg::SetCookiesForUrlWithContext(
                request,
                cookies,
                source,
                cookie_context,
            ) => {
                let cookie_context = cookie_request_context_from_ipc(&cookie_context);
                for cookie in cookies {
                    self.resource_manager.set_cookie_for_url_with_context(
                        &request,
                        cookie.into_inner(),
                        source,
                        &cookie_context,
                        http_state,
                    );
                }
                http_state.schedule_cookie_jar_persist();
            },
            CoreResourceMsg::SetCookieForUrlAsync(cookie_store_id, url, cookie, source) => {
                self.resource_manager.set_cookie_for_url(
                    &url,
                    cookie.into_inner().to_owned(),
                    source,
                    http_state,
                );
                http_state.schedule_cookie_jar_persist();
                self.send_cookie_response(http_state, cookie_store_id, CookieData::Set(Ok(())));
            },
            CoreResourceMsg::GetCookieStringForUrl(url, consumer, source) => {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_expired_cookies_for_url(&url);
                consumer.send_or_ignore(cookie_jar.cookies_for_url(&url, source));
            },
            CoreResourceMsg::GetVersionedCookieStringForUrl(url, consumer, source) => {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_expired_cookies_for_url(&url);
                let version = http_state.cookie_version.load();
                let cookies = cookie_jar.cookies_for_url(&url, source);
                drop(cookie_jar);
                consumer.send_or_ignore((version, cookies));
            },
            CoreResourceMsg::GetVersionedCookieStringForUrlWithContext(
                url,
                consumer,
                source,
                cookie_context,
            ) => {
                let cookie_context = cookie_request_context_from_ipc(&cookie_context);
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_expired_cookies_for_url(&url);
                let version = http_state.cookie_version.load();
                let cookies = cookie_jar.cookies_for_url_with_context(&url, source, &cookie_context);
                drop(cookie_jar);
                consumer.send_or_ignore((version, cookies));
            },
            CoreResourceMsg::GetCookiesForUrl(url, consumer, source) => {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_expired_cookies_for_url(&url);
                let cookies = cookie_jar
                    .cookies_data_for_url(&url, source)
                    .map(Serde)
                    .collect();
                consumer.send_or_ignore(cookies);
            },
            CoreResourceMsg::GetCookieDataForUrlAsync(cookie_store_id, url, name) => {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_expired_cookies_for_url(&url);
                let cookie = cookie_jar
                    .query_cookies(&url, name)
                    .into_iter()
                    .map(Serde)
                    .next();
                drop(cookie_jar);
                self.send_cookie_response(http_state, cookie_store_id, CookieData::Get(cookie));
            },
            CoreResourceMsg::GetAllCookieDataForUrlAsync(cookie_store_id, url, name) => {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_expired_cookies_for_url(&url);
                let cookies = cookie_jar
                    .query_cookies(&url, name)
                    .into_iter()
                    .map(Serde)
                    .collect();
                drop(cookie_jar);
                self.send_cookie_response(http_state, cookie_store_id, CookieData::GetAll(cookies));
            },
            CoreResourceMsg::EmbedderGetCookiesForUrl(operation_id, url, source) => {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_expired_cookies_for_url(&url);
                let cookies: Vec<Cookie<'static>> =
                    cookie_jar.cookies_data_for_url(&url, source).collect();
                http_state.embedder_proxy.send(
                    NetToEmbedderMsg::EmbedderCookieOperationResponseWithCookies(
                        operation_id,
                        cookies,
                    ),
                );
            },
            CoreResourceMsg::EmbedderSetCookieForUrl(operation_id, url, cookie, source) => {
                self.resource_manager.set_cookie_for_url(
                    &url,
                    cookie.into_inner(),
                    source,
                    http_state,
                );
                http_state.schedule_cookie_jar_persist();
                http_state
                    .embedder_proxy
                    .send(NetToEmbedderMsg::EmbedderCookieOperationResponse(
                        operation_id,
                    ));
            },
            CoreResourceMsg::EmbedderClearCookies(operation_id) => {
                http_state.cookie_jar.write().clear_storage(None);
                http_state.cookie_version.bump();
                http_state.schedule_cookie_jar_persist();
                http_state
                    .embedder_proxy
                    .send(NetToEmbedderMsg::EmbedderCookieOperationResponse(
                        operation_id,
                    ));
            },
            CoreResourceMsg::EmbedderClearSessionCookies(operation_id) => {
                http_state.cookie_jar.write().clear_session_cookies();
                http_state.cookie_version.bump();
                http_state.schedule_cookie_jar_persist();
                http_state
                    .embedder_proxy
                    .send(NetToEmbedderMsg::EmbedderCookieOperationResponse(
                        operation_id,
                    ));
            },
            CoreResourceMsg::NewCookieListener(cookie_store_id, callback, url) => {
                http_state
                    .cookie_listeners
                    .write()
                    .insert(cookie_store_id, (url, callback));
            },
            CoreResourceMsg::RemoveCookieListener(cookie_store_id) => {
                http_state.cookie_listeners.write().remove(&cookie_store_id);
            },
            CoreResourceMsg::NetworkMediator(mediator_chan, origin) => {
                http_state.sw_managers.write().insert(origin, mediator_chan);
            },
            CoreResourceMsg::RemoveNetworkMediator(origin) => {
                http_state.sw_managers.write().remove(&origin);
            },
            CoreResourceMsg::ListCookies(sender) => {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_all_expired_cookies();
                sender.send_or_ignore(cookie_jar.cookie_site_descriptors());
            },
            CoreResourceMsg::GetHistoryState(history_state_id, consumer) => {
                let history_states = http_state.history_states.read();
                consumer.send_or_ignore(history_states.get(&history_state_id).cloned());
            },
            CoreResourceMsg::SetHistoryState(history_state_id, structured_data) => {
                let mut history_states = http_state.history_states.write();
                history_states.insert(history_state_id, structured_data);
            },
            CoreResourceMsg::RemoveHistoryStates(states_to_remove) => {
                let mut history_states = http_state.history_states.write();
                for history_state in states_to_remove {
                    history_states.remove(&history_state);
                }
            },
            CoreResourceMsg::GetCacheEntries(sender) => {
                sender.send_or_ignore(http_state.http_cache.cache_entry_descriptors());
            },
            CoreResourceMsg::ClearCache(sender) => {
                http_state.http_cache.clear();
                if let Some(sender) = sender {
                    sender.send_or_ignore(());
                }
            },
            CoreResourceMsg::ToFileManager(msg) => self.resource_manager.filemanager.handle(msg),
            CoreResourceMsg::TotalSizeOfInFlightKeepAliveRecords(pipeline_id, sender) => {
                let total = self
                    .resource_manager
                    .in_flight_keep_alive_records
                    .lock()
                    .get(&pipeline_id)
                    .map(|records| {
                        records
                            .iter()
                            .map(|record| record.keep_alive_body_length)
                            .sum()
                    })
                    .unwrap_or_default();
                sender.send_or_ignore(total);
            },
            CoreResourceMsg::Exit(sender) => {
                if let Some(ref config_dir) = self.config_dir {
                    let auth_cache = http_state.auth_cache.read();
                    servo_base::write_json_to_file(&*auth_cache, config_dir, "auth_cache.json");
                    let hsts = http_state.hsts_list.read();
                    servo_base::write_json_to_file(&*hsts, config_dir, "hsts_list.json");
                }
                http_state.persist_cookie_jar_now();
                http_state
                    .persist_disabled
                    .store(true, std::sync::atomic::Ordering::Release);
                self.resource_manager.exit();

                let _ = sender.send(());
                return false;
            },
            // Ignore these messages as they are only sent on very specific channels.
            CoreResourceMsg::CollectMemoryReport(_) |
            CoreResourceMsg::RevokeTokenForFile(..) |
            CoreResourceMsg::RefreshTokenForFile(..) => {},
        }
        true
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, MallocSizeOf)]
pub struct AuthCacheEntry {
    pub user_name: String,
    pub password: String,
}

impl Default for AuthCache {
    fn default() -> Self {
        Self {
            version: 1,
            entries: HashMap::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, MallocSizeOf)]
pub struct AuthCache {
    pub version: u32,
    pub entries: HashMap<String, AuthCacheEntry>,
}

#[cfg(feature = "devtools")]
type DevtoolsMessage = devtools_traits::DevtoolsControlMsg;

#[cfg(not(feature = "devtools"))]
type DevtoolsMessage = ();

pub struct CoreResourceManager {
    devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
    filemanager: FileManager,
    request_interceptor: RequestInterceptor,
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    preloaded_resources: SharedPreloadedResources,
    /// <https://fetch.spec.whatwg.org/#concept-fetch-record>
    in_flight_keep_alive_records: SharedInflightKeepAliveRecords,
}

impl CoreResourceManager {
    pub fn new(
        devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
        _profiler_chan: ProfilerChan,
        embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
        ca_certificates: CACertificates<'static>,
        ignore_certificate_errors: bool,
        blob_token_communicator: Arc<Mutex<BlobTokenCommunicator>>,
    ) -> CoreResourceManager {
        CoreResourceManager {
            devtools_sender,
            filemanager: FileManager::new(embedder_proxy.clone(), blob_token_communicator),
            request_interceptor: RequestInterceptor::new(embedder_proxy),
            ca_certificates,
            ignore_certificate_errors,
            preloaded_resources: Default::default(),
            in_flight_keep_alive_records: Default::default(),
        }
    }

    fn handle_preloaded_response(
        preloaded_resources: SharedPreloadedResources,
        preload_id: PreloadId,
        response: Response,
    ) {
        // https://html.spec.whatwg.org/multipage/#preload
        // Step 11.1. If bodyBytes is a byte sequence, then set response's body to bodyBytes as a body.
        // Step 11.2. Otherwise, set response to a network error.
        let response = response
            .get_network_error()
            .map(|_| {
                Response::network_error(NetworkError::ResourceLoadError("Failed to preload".into()))
            })
            .unwrap_or(response);
        let mut preloaded_resources = preloaded_resources.lock().unwrap();
        // Step 11.5. If entry's on response available is null, then set entry's response to response;
        // otherwise call entry's on response available given response.
        if let Some(entry) = preloaded_resources.get_mut(&preload_id) {
            entry.with_response(response);
        }
    }

    /// Exit the core resource manager.
    pub fn exit(&mut self) {
        debug!("Exited CoreResourceManager");
    }

    fn set_cookie_for_url(
        &mut self,
        request: &ServoUrl,
        cookie: Cookie<'static>,
        source: CookieSource,
        http_state: &Arc<HttpState>,
    ) {
        self.set_cookie_for_url_with_context(
            request,
            cookie,
            source,
            &CookieRequestContext::default(),
            http_state,
        );
    }

    fn set_cookie_for_url_with_context(
        &mut self,
        request: &ServoUrl,
        cookie: Cookie<'static>,
        source: CookieSource,
        cookie_context: &CookieRequestContext,
        http_state: &Arc<HttpState>,
    ) {
        if let Some(cookie) =
            ServoCookie::new_wrapped_with_context(cookie, request, source, cookie_context)
        {
            let change = {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.push_with_change(cookie, request, source)
            };
            http_state.cookie_version.bump();
            http_state.notify_cookie_change(change);
        }
    }

    fn fetch<Target: 'static + FetchTaskTarget + Send>(
        &self,
        request_builder: RequestBuilder,
        res_init_: Option<ResponseInit>,
        mut sender: Target,
        http_state: &Arc<HttpState>,
        cancellation_listener: Arc<CancellationListener>,
        protocols: Arc<ProtocolRegistry>,
    ) {
        let http_state = http_state.clone();
        #[cfg(feature = "devtools")]
        let devtools_chan = self.devtools_sender.clone();
        let filemanager = self.filemanager.clone();
        let request_interceptor = self.request_interceptor.clone();

        let timing_type = match request_builder.destination {
            Destination::Document => ResourceTimingType::Navigation,
            _ => ResourceTimingType::Resource,
        };

        let request = request_builder.build();
        let url = request.current_url();

        // In the case of a valid blob URL, acquiring a token granting access to a file,
        // regardless if the URL is revoked after token acquisition.
        //
        // Ideally all callers should have claimed the blob entry themselves, but we're not there
        // yet.
        let (file_token, blob_url_file_id) = match url.scheme() {
            "blob" => {
                if let Some(token) = request.current_url_with_blob_claim().token() {
                    (FileTokenCheck::Required(token.token), Some(token.file_id))
                } else if let Ok(id) = parse_blob_url(&url) {
                    // See https://github.com/servo/servo/issues/25226
                    log::warn!(
                        "Failed to claim blob URL entry of valid blob URL before passing it to `net`. This causes race conditions."
                    );
                    (self.filemanager.get_token_for_file(&id, false), Some(id))
                } else {
                    (FileTokenCheck::ShouldFail, None)
                }
            },
            _ => (FileTokenCheck::NotRequired, None),
        };

        let ca_certificates = self.ca_certificates.clone();
        let ignore_certificate_errors = self.ignore_certificate_errors;
        let in_flight_keep_alive_records = self.in_flight_keep_alive_records.clone();
        let preloaded_resources = self.preloaded_resources.clone();
        if let Some(ref preload_id) = request.preload_id {
            let mut preloaded_resources = self.preloaded_resources.lock().unwrap();
            let entry = PreloadEntry::new(request.integrity_metadata.clone());
            preloaded_resources.insert(preload_id.clone(), entry);
        }

        spawn_task(async move {
            // XXXManishearth: Check origin against pipeline id (also ensure that the mode is allowed)
            // todo load context / mimesniff in fetch
            // todo referrer policy?
            // todo service worker stuff
            let context = FetchContext {
                state: http_state,
                user_agent: servo_config::pref!(user_agent),
                #[cfg(feature = "devtools")]
                devtools_chan,
                filemanager,
                file_token,
                request_interceptor: Arc::new(TokioMutex::new(request_interceptor)),
                cancellation_listener,
                protocols,
                websocket_chan: None,
                ca_certificates,
                ignore_certificate_errors,
                preloaded_resources: preloaded_resources.clone(),
                in_flight_keep_alive_records,
            };

            match res_init_ {
                Some(res_init) => {
                    let response = Response::from_init(res_init, timing_type);

                    let timing = ResourceFetchTiming::new(request.timing_type()).into();
                    let mut fetch_params = FetchParams::new(request, timing);
                    let mut request_body_stream_closer =
                        AutoRequestBodyStreamCloser::new(fetch_params.request.body.as_ref());
                    let cors_flag = fetch_params.request.mode != RequestMode::Navigate;
                    let response = http_redirect_fetch(
                        &mut fetch_params,
                        response,
                        cors_flag,
                        &mut sender,
                        &mut None,
                        &context,
                    )
                    .await;
                    if transfers_request_body_stream_to_later_manual_redirect(
                        &fetch_params.request,
                        &response,
                    ) {
                        request_body_stream_closer.disarm();
                    }
                },
                None => {
                    let preload_id = request.preload_id.clone();
                    let response = fetch(request, &mut sender, &context).await;
                    if let Some(preload_id) = preload_id {
                        Self::handle_preloaded_response(preloaded_resources, preload_id, response);
                    }
                },
            };

            // Remove token after fetch.
            if let Some(id) = blob_url_file_id.as_ref() {
                context
                    .filemanager
                    .invalidate_token(&context.file_token, id);
            }
        });
    }

    /// <https://websockets.spec.whatwg.org/#concept-websocket-establish>
    fn websocket_connect(
        &self,
        mut request: RequestBuilder,
        event_sender: ProfileGenericCallback<WebSocketNetworkEvent>,
        action_receiver: CallbackSetter<WebSocketDomAction>,
        http_state: &Arc<HttpState>,
        cancellation_listener: Arc<CancellationListener>,
        protocols: Arc<ProtocolRegistry>,
    ) {
        let http_state = http_state.clone();
        #[cfg(feature = "devtools")]
        let devtools_chan = self.devtools_sender.clone();
        let filemanager = self.filemanager.clone();
        let request_interceptor = self.request_interceptor.clone();

        let ca_certificates = self.ca_certificates.clone();
        let ignore_certificate_errors = self.ignore_certificate_errors;
        let in_flight_keep_alive_records = self.in_flight_keep_alive_records.clone();
        let preloaded_resources = self.preloaded_resources.clone();

        spawn_task(async move {
            let mut event_sender = event_sender;

            // Let requestURL be a copy of url, with its scheme set to "http", if url’s scheme is
            // "ws"; otherwise to "https"
            let scheme = match request.url.scheme() {
                "ws" => "http",
                _ => "https",
            };
            request
                .url
                .as_mut_url()
                .set_scheme(scheme)
                .unwrap_or_else(|_| panic!("Can't set scheme to {scheme}"));

            match create_handshake_request(request, http_state.clone()) {
                Ok(request) => {
                    let context = FetchContext {
                        state: http_state,
                        user_agent: servo_config::pref!(user_agent),
                        #[cfg(feature = "devtools")]
                        devtools_chan,
                        filemanager,
                        file_token: FileTokenCheck::NotRequired,
                        request_interceptor: Arc::new(TokioMutex::new(request_interceptor)),
                        cancellation_listener,
                        protocols: protocols.clone(),
                        websocket_chan: Some(Arc::new(Mutex::new(WebSocketChannel::new(
                            event_sender.clone(),
                            Some(action_receiver),
                        )))),
                        ca_certificates,
                        ignore_certificate_errors,
                        preloaded_resources,
                        in_flight_keep_alive_records,
                    };
                    fetch(request, &mut event_sender, &context).await;
                },
                Err(e) => {
                    trace!("unable to create websocket handshake request {:?}", e);
                    let _ = event_sender.send(WebSocketNetworkEvent::Fail);
                },
            }
        });
    }
}
