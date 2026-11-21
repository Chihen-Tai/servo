/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::ElementBinding::ElementMethods;
use crate::dom::bindings::codegen::Bindings::SVGTransformListBinding::SVGTransformListMethods;
use crate::dom::bindings::codegen::UnionTypes::TrustedHTMLOrTrustedScriptOrTrustedScriptURLOrString as TrustedTypeOrString;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::svg::svgtransform::SVGTransform;

/// <https://svgwg.org/svg2-draft/coords.html#InterfaceSVGTransformList>
///
/// ponytail: the list is write-through only. It starts empty instead of parsing the attribute
/// the element was created with, and changing an SVGTransform after it was added does not
/// update the attribute. Parse the attribute and track item changes when a page needs to read
/// transforms back.
#[dom_struct]
pub(crate) struct SVGTransformList {
    reflector_: Reflector,
    element: Dom<Element>,
    #[ignore_malloc_size_of = "static"]
    attribute: &'static str,
    items: DomRefCell<Vec<Dom<SVGTransform>>>,
}

impl SVGTransformList {
    pub(crate) fn new(
        cx: &mut JSContext,
        element: &Element,
        attribute: &'static str,
    ) -> DomRoot<SVGTransformList> {
        reflect_dom_object(
            cx,
            Box::new(SVGTransformList {
                reflector_: Reflector::new(),
                element: Dom::from_ref(element),
                attribute,
                items: Default::default(),
            }),
            &*element.global(),
        )
    }

    /// Reflect the list into the element's attribute.
    fn update_attribute(&self, cx: &mut JSContext) {
        let value = self
            .items
            .borrow()
            .iter()
            .map(|item| item.serialize())
            .collect::<Vec<_>>()
            .join(" ");
        let _ = self.element.SetAttribute(
            cx,
            DOMString::from(self.attribute),
            TrustedTypeOrString::String(DOMString::from(value)),
        );
    }
}

impl SVGTransformListMethods<crate::DomTypeHolder> for SVGTransformList {
    fn Length(&self) -> u32 {
        self.items.borrow().len() as u32
    }

    fn NumberOfItems(&self) -> u32 {
        self.Length()
    }

    fn Clear(&self, cx: &mut JSContext) {
        self.items.borrow_mut().clear();
        self.update_attribute(cx);
    }

    fn Initialize(&self, cx: &mut JSContext, new_item: &SVGTransform) -> DomRoot<SVGTransform> {
        *self.items.borrow_mut() = vec![Dom::from_ref(new_item)];
        self.update_attribute(cx);
        DomRoot::from_ref(new_item)
    }

    fn GetItem(&self, index: u32) -> Fallible<DomRoot<SVGTransform>> {
        self.items
            .borrow()
            .get(index as usize)
            .map(|item| DomRoot::from_ref(&**item))
            .ok_or(Error::IndexSize(None))
    }

    fn IndexedGetter(&self, index: u32) -> Fallible<Option<DomRoot<SVGTransform>>> {
        Ok(self.GetItem(index).ok())
    }

    fn RemoveItem(&self, cx: &mut JSContext, index: u32) -> Fallible<DomRoot<SVGTransform>> {
        let index = index as usize;
        if index >= self.items.borrow().len() {
            return Err(Error::IndexSize(None));
        }
        let removed = DomRoot::from_ref(&*self.items.borrow_mut().remove(index));
        self.update_attribute(cx);
        Ok(removed)
    }

    fn AppendItem(&self, cx: &mut JSContext, new_item: &SVGTransform) -> DomRoot<SVGTransform> {
        self.items.borrow_mut().push(Dom::from_ref(new_item));
        self.update_attribute(cx);
        DomRoot::from_ref(new_item)
    }
}
