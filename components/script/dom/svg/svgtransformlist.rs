/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use euclid::default::Transform2D;
use html5ever::{LocalName, ns};
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use style::attr::AttrValue;

use crate::dom::bindings::codegen::Bindings::DOMMatrixBinding::DOMMatrix2DInit;
use crate::dom::bindings::codegen::Bindings::SVGTransformListBinding::SVGTransformListMethods;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::dommatrixreadonly::dommatrix2dinit_to_matrix;
use crate::dom::element::Element;
use crate::dom::node::NodeTraits;
use crate::dom::svg::svgtransform::{ParsedTransform, SVGTransform};

#[dom_struct]
pub(crate) struct SVGTransformList {
    reflector_: Reflector,
    owner: Dom<Element>,
    #[no_trace]
    attr_name: LocalName,
    items: DomRefCell<Vec<Dom<SVGTransform>>>,
    read_only: bool,
    syncing: Cell<bool>,
}

fn parse_numbers(args: &str) -> Option<Vec<f64>> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        for tok in part.split_ascii_whitespace() {
            let v = tok.parse::<f64>().ok().filter(|v| v.is_finite())?;
            out.push(v);
        }
    }
    Some(out)
}

pub(crate) fn parse_transform_attribute(
    owner: &Element,
    attr_name: &LocalName,
) -> Vec<ParsedTransform> {
    let raw = owner
        .get_attribute_string_value_with_namespace(&ns!(), attr_name)
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut rest = raw.trim();
    if rest.is_empty() || rest == "none" {
        return out;
    }

    let mut first = true;
    while !rest.is_empty() {
        if !first && let Some(after_comma) = rest.strip_prefix(',') {
            rest = after_comma.trim_start();
            if rest.is_empty() {
                return Vec::new();
            }
        }
        first = false;

        let Some(open) = rest.find('(') else {
            return Vec::new();
        };
        let Some(close_rel) = rest[open + 1..].find(')') else {
            return Vec::new();
        };
        let name = rest[..open].trim_end();
        let args = &rest[open + 1..open + 1 + close_rel];
        let Some(nums) = parse_numbers(args) else {
            return Vec::new();
        };

        let parsed = match name {
            "translate" if nums.len() == 1 || nums.len() == 2 => {
                let tx = nums[0] as f32;
                let ty = *nums.get(1).unwrap_or(&0.0) as f32;
                (tx.is_finite() && ty.is_finite()).then(|| ParsedTransform::translate(tx, ty))
            },
            "scale" if nums.len() == 1 || nums.len() == 2 => {
                let sx = nums[0] as f32;
                let sy = *nums.get(1).unwrap_or(&nums[0]) as f32;
                (sx.is_finite() && sy.is_finite()).then(|| ParsedTransform::scale(sx, sy))
            },
            "rotate" if nums.len() == 1 || nums.len() == 3 => {
                let a = nums[0] as f32;
                let cx_f = *nums.get(1).unwrap_or(&0.0) as f32;
                let cy_f = *nums.get(2).unwrap_or(&0.0) as f32;
                (a.is_finite() && cx_f.is_finite() && cy_f.is_finite())
                    .then(|| ParsedTransform::rotate(a, cx_f, cy_f))
            },
            "skewX" if nums.len() == 1 => {
                let a = nums[0] as f32;
                a.is_finite().then(|| ParsedTransform::skew_x(a))
            },
            "skewY" if nums.len() == 1 => {
                let a = nums[0] as f32;
                a.is_finite().then(|| ParsedTransform::skew_y(a))
            },
            "matrix" if nums.len() == 6 => Some(ParsedTransform::matrix(Transform2D::new(
                nums[0], nums[1], nums[2], nums[3], nums[4], nums[5],
            ))),
            _ => None,
        };

        let Some(item) = parsed else {
            return Vec::new();
        };
        out.push(item);
        rest = rest[open + 1 + close_rel + 1..].trim();
    }

    out
}

impl SVGTransformList {
    fn new_inherited(
        owner: &Element,
        attr_name: LocalName,
        initial: Vec<DomRoot<SVGTransform>>,
        read_only: bool,
    ) -> Self {
        Self {
            reflector_: Reflector::new(),
            owner: Dom::from_ref(owner),
            attr_name,
            items: DomRefCell::new(initial.iter().map(|i| Dom::from_ref(&**i)).collect()),
            read_only,
            syncing: Cell::new(false),
        }
    }

    fn new_with_read_only(
        cx: &mut JSContext,
        owner: &Element,
        attr_name: LocalName,
        read_only: bool,
    ) -> DomRoot<Self> {
        let global = owner.owner_window();
        let global = global.as_global_scope();
        let initial: Vec<DomRoot<SVGTransform>> = parse_transform_attribute(owner, &attr_name)
            .iter()
            .map(|parsed| SVGTransform::new_from_parsed(cx, global, parsed))
            .collect();
        let list = reflect_dom_object(
            cx,
            Box::new(Self::new_inherited(owner, attr_name, initial, read_only)),
            &*owner.owner_window(),
        );
        for item in list.items.borrow().iter() {
            item.set_owner(Some(&list));
        }
        list
    }

    pub(crate) fn new(cx: &mut JSContext, owner: &Element, attr_name: LocalName) -> DomRoot<Self> {
        Self::new_with_read_only(cx, owner, attr_name, false)
    }

    pub(crate) fn new_readonly(
        cx: &mut JSContext,
        owner: &Element,
        attr_name: LocalName,
    ) -> DomRoot<Self> {
        Self::new_with_read_only(cx, owner, attr_name, true)
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn ensure_writable(&self) -> ErrorResult {
        if self.read_only {
            return Err(Error::NoModificationAllowed(None));
        }
        Ok(())
    }

    fn resolve_inserted_item(
        &self,
        cx: &mut JSContext,
        new_item: &SVGTransform,
    ) -> DomRoot<SVGTransform> {
        if new_item.owner().is_some() {
            SVGTransform::clone_detached(cx, &self.global(), new_item)
        } else {
            DomRoot::from_ref(new_item)
        }
    }

    pub(crate) fn synchronize_from_attribute(&self, cx: &mut JSContext) {
        if self.syncing.get() {
            return;
        }
        let parsed = parse_transform_attribute(&self.owner, &self.attr_name);
        let new_len = parsed.len();
        let existing_len = {
            let mut items = self.items.borrow_mut();
            while items.len() > new_len {
                if let Some(removed) = items.pop() {
                    removed.set_owner(None);
                }
            }
            for (item, val) in items.iter().zip(parsed.iter()) {
                item.apply_parsed(val);
            }
            items.len()
        };
        if existing_len < new_len {
            let global = self.global();
            let added: Vec<DomRoot<SVGTransform>> = parsed[existing_len..]
                .iter()
                .map(|val| SVGTransform::new_from_parsed(cx, &global, val))
                .collect();
            let mut items = self.items.borrow_mut();
            for item in added {
                item.set_owner(Some(self));
                items.push(Dom::from_ref(&*item));
            }
        }
    }

    pub(crate) fn sync_attribute(&self, cx: &mut JSContext) {
        if self.read_only {
            return;
        }
        let serialized = {
            let items = self.items.borrow();
            if items.is_empty() {
                None
            } else {
                let parts: Vec<String> = items.iter().map(|i| i.to_svg_string()).collect();
                Some(parts.join(" "))
            }
        };
        self.syncing.set(true);
        match serialized {
            Some(value) => {
                self.owner.set_attribute_with_namespace(
                    cx,
                    self.attr_name.clone(),
                    AttrValue::String(value),
                    self.attr_name.clone(),
                    ns!(),
                    None,
                );
            },
            None => {
                self.owner.remove_attribute(cx, &ns!(), &self.attr_name);
            },
        }
        self.syncing.set(false);
    }

    fn clear_items(&self) {
        let mut items = self.items.borrow_mut();
        for item in items.drain(..) {
            item.set_owner(None);
        }
    }
}

impl SVGTransformListMethods<crate::DomTypeHolder> for SVGTransformList {
    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__length>
    fn Length(&self) -> u32 {
        self.items.borrow().len() as u32
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__numberOfItems>
    fn NumberOfItems(&self) -> u32 {
        self.items.borrow().len() as u32
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__clear>
    fn Clear(&self, cx: &mut JSContext) -> ErrorResult {
        self.ensure_writable()?;
        self.clear_items();
        self.sync_attribute(cx);
        Ok(())
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__initialize>
    fn Initialize(
        &self,
        cx: &mut JSContext,
        new_item: &SVGTransform,
    ) -> Fallible<DomRoot<SVGTransform>> {
        self.ensure_writable()?;
        let item = self.resolve_inserted_item(cx, new_item);
        self.clear_items();
        item.set_owner(Some(self));
        self.items.borrow_mut().push(Dom::from_ref(&*item));
        self.sync_attribute(cx);
        Ok(item)
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__getItem>
    fn GetItem(&self, index: u32) -> Fallible<DomRoot<SVGTransform>> {
        self.items
            .borrow()
            .get(index as usize)
            .map(Dom::as_rooted)
            .ok_or(Error::IndexSize(None))
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__insertItemBefore>
    fn InsertItemBefore(
        &self,
        cx: &mut JSContext,
        new_item: &SVGTransform,
        index: u32,
    ) -> Fallible<DomRoot<SVGTransform>> {
        self.ensure_writable()?;
        let item = self.resolve_inserted_item(cx, new_item);
        {
            let mut items = self.items.borrow_mut();
            let pos = (index as usize).min(items.len());
            item.set_owner(Some(self));
            items.insert(pos, Dom::from_ref(&*item));
        }
        self.sync_attribute(cx);
        Ok(item)
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__replaceItem>
    fn ReplaceItem(
        &self,
        cx: &mut JSContext,
        new_item: &SVGTransform,
        index: u32,
    ) -> Fallible<DomRoot<SVGTransform>> {
        self.ensure_writable()?;
        let len = self.items.borrow().len();
        if (index as usize) >= len {
            return Err(Error::IndexSize(None));
        }
        let item = self.resolve_inserted_item(cx, new_item);
        {
            let mut items = self.items.borrow_mut();
            let Some(slot) = items.get_mut(index as usize) else {
                return Err(Error::IndexSize(None));
            };
            slot.set_owner(None);
            item.set_owner(Some(self));
            *slot = Dom::from_ref(&*item);
        }
        self.sync_attribute(cx);
        Ok(item)
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__removeItem>
    fn RemoveItem(&self, cx: &mut JSContext, index: u32) -> Fallible<DomRoot<SVGTransform>> {
        self.ensure_writable()?;
        let removed = {
            let mut items = self.items.borrow_mut();
            if (index as usize) >= items.len() {
                return Err(Error::IndexSize(None));
            }
            let item = items.remove(index as usize);
            item.set_owner(None);
            DomRoot::from_ref(&*item)
        };
        self.sync_attribute(cx);
        Ok(removed)
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__appendItem>
    fn AppendItem(
        &self,
        cx: &mut JSContext,
        new_item: &SVGTransform,
    ) -> Fallible<DomRoot<SVGTransform>> {
        self.ensure_writable()?;
        let item = self.resolve_inserted_item(cx, new_item);
        item.set_owner(Some(self));
        self.items.borrow_mut().push(Dom::from_ref(&*item));
        self.sync_attribute(cx);
        Ok(item)
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__IndexedSetter>
    fn IndexedSetter(
        &self,
        cx: &mut JSContext,
        index: u32,
        new_item: &SVGTransform,
    ) -> ErrorResult {
        self.ReplaceItem(cx, new_item, index).map(|_| ())
    }

    fn IndexedGetter(&self, index: u32) -> Option<DomRoot<SVGTransform>> {
        self.items.borrow().get(index as usize).map(Dom::as_rooted)
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__createSVGTransformFromMatrix>
    fn CreateSVGTransformFromMatrix(
        &self,
        cx: &mut JSContext,
        matrix: &DOMMatrix2DInit,
    ) -> Fallible<DomRoot<SVGTransform>> {
        let m = dommatrix2dinit_to_matrix(matrix)?;
        Ok(SVGTransform::new_with_matrix(cx, &self.global(), m))
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__consolidate>
    fn Consolidate(&self, cx: &mut JSContext) -> Fallible<Option<DomRoot<SVGTransform>>> {
        self.ensure_writable()?;
        let matrices: Vec<[f64; 6]> = self
            .items
            .borrow()
            .iter()
            .map(|i| i.matrix_2d_array())
            .collect();
        if matrices.is_empty() {
            return Ok(None);
        }

        let mut acc = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        for [a2, b2, c2, d2, e2, f2] in matrices {
            let [a1, b1, c1, d1, e1, f1] = acc;
            acc = [
                a1 * a2 + c1 * b2,
                b1 * a2 + d1 * b2,
                a1 * c2 + c1 * d2,
                b1 * c2 + d1 * d2,
                a1 * e2 + c1 * f2 + e1,
                b1 * e2 + d1 * f2 + f1,
            ];
        }

        let consolidated = SVGTransform::new_with_matrix(
            cx,
            &self.global(),
            Transform2D::new(acc[0], acc[1], acc[2], acc[3], acc[4], acc[5]),
        );
        self.clear_items();
        consolidated.set_owner(Some(self));
        self.items.borrow_mut().push(Dom::from_ref(&*consolidated));
        self.sync_attribute(cx);
        Ok(Some(consolidated))
    }
}
