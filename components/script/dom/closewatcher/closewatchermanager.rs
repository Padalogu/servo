/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, Ref, RefMut};
use std::rc::Rc;

use js::context::{JSContext, NoGC};
use script_bindings::cell::DomRefCell;

use crate::dom::internalclosewatcher::InternalCloseWatcher;

/// <https://html.spec.whatwg.org/multipage/#close-watcher-manager>
#[derive(JSTraceable, MallocSizeOf)]
pub(crate) struct CloseWatcherManager {
    /// <https://html.spec.whatwg.org/multipage/#close-watcher-manager-groups>
    #[conditional_malloc_size_of]
    groups: DomRefCell<Vec<Vec<Rc<InternalCloseWatcher>>>>,
    /// <https://html.spec.whatwg.org/multipage/#close-watcher-manager-allowed-number-of-groups>
    allowed_number_of_groups: Cell<usize>,
    /// <https://html.spec.whatwg.org/multipage/#close-watcher-manager-next>
    next_user_interaction_allows_a_new_group: Cell<bool>,
}

impl CloseWatcherManager {
    pub(crate) fn new() -> Self {
        Self {
            groups: Default::default(),
            allowed_number_of_groups: Cell::new(1),
            next_user_interaction_allows_a_new_group: Cell::new(true),
        }
    }

    pub(crate) fn groups(&self) -> Ref<'_, Vec<Vec<Rc<InternalCloseWatcher>>>> {
        self.groups.borrow()
    }

    pub(crate) fn groups_mut<'a: 'r, 'no_gc: 'r, 'r>(
        &'a self,
        no_gc: &'no_gc NoGC,
    ) -> RefMut<'r, Vec<Vec<Rc<InternalCloseWatcher>>>> {
        self.groups.safe_borrow_mut(no_gc)
    }

    pub(crate) fn allowed_number_of_groups(&self) -> usize {
        self.allowed_number_of_groups.get()
    }

    pub(crate) fn increment_allowed_number_of_groups(&self) {
        self.allowed_number_of_groups
            .update(|allowed_number_of_groups| allowed_number_of_groups + 1);
    }

    pub(crate) fn next_user_interaction_allows_a_new_group(&self) -> bool {
        self.next_user_interaction_allows_a_new_group.get()
    }

    pub(crate) fn set_next_user_interaction_allows_a_new_group(&self, value: bool) {
        self.next_user_interaction_allows_a_new_group.set(value);
    }

    /// <https://html.spec.whatwg.org/multipage/#process-close-watchers>
    pub(crate) fn process_close_watchers(&self, cx: &mut JSContext) -> bool {
        let mut processed_a_close_watcher = false;
        let target_group = self
            .groups
            .borrow()
            .iter()
            .rev()
            .find(|group| {
                group
                    .iter()
                    .any(|watcher| watcher.is_active() && watcher.get_enabled_state())
            })
            .cloned();

        if let Some(group) = target_group {
            for close_watcher in group.into_iter().rev() {
                if !close_watcher.is_active() || !close_watcher.get_enabled_state() {
                    continue;
                }
                processed_a_close_watcher = true;
                if !close_watcher.request_to_close(cx, true) {
                    break;
                }
            }
        }

        if self.allowed_number_of_groups.get() > 1 {
            self.allowed_number_of_groups
                .update(|allowed| allowed.saturating_sub(1));
        }

        processed_a_close_watcher
    }
}
