/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(unsafe_code)]

//! A crate to hold very common types in Servo.
//!
//! You should almost never need to add a data type to this crate. Instead look for
//! a more shared crate that has fewer dependents.

pub mod cross_process_instant;
pub mod generic_channel;
#[macro_use]
pub mod id;
pub mod print_tree;
mod rope;
pub mod text;
pub mod threadboost;
pub mod threadpool;
mod unicode_block;

use std::fs::{self, OpenOptions};
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use log::{trace, warn};
use malloc_size_of_derive::MallocSizeOf;
pub use rope::{Rope, RopeChars, RopeIndex, RopeMovement, RopeSlice};
use serde::{Deserialize, Serialize};
use webrender_api::Epoch as WebRenderEpoch;

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn read_json_from_file<T>(data: &mut T, config_dir: &Path, filename: &str)
where
    T: for<'de> Deserialize<'de>,
{
    let path = config_dir.join(filename);
    let display = path.display();

    let file = match fs::File::open(&path) {
        Err(why) => {
            warn!("couldn't open {}: {}", display, why);
            return;
        },
        Ok(file) => file,
    };
    let buf_reader = BufReader::new(file);

    match serde_json::from_reader(buf_reader) {
        Ok(decoded_buffer) => *data = decoded_buffer,
        Err(why) => warn!("Could not deserialize file {}", why),
    }
}

pub fn write_json_to_file<T>(data: &T, config_dir: &Path, filename: &str)
where
    T: Serialize,
{
    if let Err(why) = fs::create_dir_all(config_dir) {
        warn!("couldn't create dir {}: {}", config_dir.display(), why);
        return;
    }

    let path = config_dir.join(filename);
    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = config_dir.join(format!(".{filename}.tmp.{}.{seq}", std::process::id()));
    let is_sensitive = matches!(filename, "cookie_jar.json" | "auth_cache.json");

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    if is_sensitive {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }

    let mut file = match open_opts.open(&tmp_path) {
        Err(why) => {
            warn!("couldn't create {}: {}", tmp_path.display(), why);
            return;
        },
        Ok(file) => file,
    };

    #[cfg(unix)]
    if is_sensitive {
        use std::os::unix::fs::PermissionsExt;
        if let Err(why) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
            warn!("couldn't set 0600 permissions on {}: {}", tmp_path.display(), why);
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return;
        }
    }

    let write_res = {
        let mut writer = BufWriter::new(&mut file);
        serde_json::to_writer_pretty(&mut writer, data)
            .map_err(std::io::Error::other)
            .and_then(|()| writer.flush())
    };
    if let Err(why) = write_res {
        warn!("Could not serialize to {}: {}", tmp_path.display(), why);
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return;
    }

    if let Err(why) = file.sync_all() {
        warn!("Could not sync {}: {}", tmp_path.display(), why);
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return;
    }
    drop(file);

    if let Err(why) = fs::rename(&tmp_path, &path) {
        warn!(
            "Could not replace {} from {}: {}",
            path.display(),
            tmp_path.display(),
            why
        );
        let _ = fs::remove_file(&tmp_path);
        return;
    }

    trace!("successfully wrote to {}", path.display());
}

/// A struct for denoting the age of messages; prevents race conditions.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Deserialize,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    MallocSizeOf,
)]
pub struct Epoch(pub u32);

impl Epoch {
    pub fn next(&self) -> Self {
        Self(self.0 + 1)
    }
}

impl From<Epoch> for WebRenderEpoch {
    fn from(val: Epoch) -> Self {
        WebRenderEpoch(val.0)
    }
}

pub trait WebRenderEpochToU16 {
    fn as_u16(&self) -> u16;
}

impl WebRenderEpochToU16 for WebRenderEpoch {
    /// The value of this [`Epoch`] as a u16 value. Note that if this Epoch's
    /// value is more than u16::MAX, then the return value will be modulo
    /// u16::MAX.
    fn as_u16(&self) -> u16 {
        (self.0 % u16::MAX as u32) as u16
    }
}
