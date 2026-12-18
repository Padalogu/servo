/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use atomic_refcell::AtomicRefCell;
use dom_struct::dom_struct;
use indexmap::IndexSet;
use js::context::JSContext;
use script_bindings::codegen::GenericBindings::ViewTransitionBinding::ViewTransitionTypeSetMethods;
use script_bindings::like::Setlike;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;

use crate::dom::window::Window;

/// <https://drafts.csswg.org/css-view-transitions-2/#viewtransitiontypeset>
#[dom_struct]
pub(crate) struct ViewTransitionTypeSet {
    reflector: Reflector,
    #[no_trace]
    internal: AtomicRefCell<IndexSet<DOMString>>,
}

impl ViewTransitionTypeSet {
    fn new_inherited(initial_types: Option<Vec<DOMString>>) -> Self {
        let mut set = IndexSet::new();
        if let Some(types) = initial_types {
            for ty in types {
                set.insert(ty);
            }
        }
        Self {
            reflector: Reflector::new(),
            internal: AtomicRefCell::new(set),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        initial_types: Option<Vec<DOMString>>,
    ) -> DomRoot<Self> {
        reflect_dom_object(cx, Box::new(Self::new_inherited(initial_types)), window)
    }
}

impl Setlike for ViewTransitionTypeSet {
    type Key = DOMString;

    #[inline(always)]
    fn get_index(&self, cx: &mut JSContext, index: u32) -> Option<Self::Key> {
        self.internal.get_index(cx, index)
    }

    #[inline(always)]
    fn size(&self, cx: &mut JSContext) -> u32 {
        self.internal.size(cx)
    }

    #[inline(always)]
    fn add(&self, cx: &mut JSContext, key: Self::Key) {
        self.internal.add(cx, key);
    }

    #[inline(always)]
    fn has(&self, cx: &mut JSContext, key: Self::Key) -> bool {
        self.internal.has(cx, key)
    }

    #[inline(always)]
    fn clear(&self, cx: &mut JSContext) {
        self.internal.clear(cx);
    }

    #[inline(always)]
    fn delete(&self, cx: &mut JSContext, key: Self::Key) -> bool {
        self.internal.delete(cx, key)
    }
}

impl ViewTransitionTypeSetMethods<crate::DomTypeHolder> for ViewTransitionTypeSet {
    fn Size(&self) -> u32 {
        self.internal.borrow().len() as u32
    }
}
