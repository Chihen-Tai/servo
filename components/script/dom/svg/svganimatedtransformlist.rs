/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::SVGAnimatedTransformListBinding::SVGAnimatedTransformListMethods;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::element::Element;
use crate::dom::svg::svgtransformlist::SVGTransformList;

/// <https://svgwg.org/svg2-draft/coords.html#InterfaceSVGAnimatedTransformList>
///
/// Servo does not run SMIL animations, so `animVal` is the same list as `baseVal`.
#[dom_struct]
pub(crate) struct SVGAnimatedTransformList {
    reflector_: Reflector,
    base_val: Dom<SVGTransformList>,
}

impl SVGAnimatedTransformList {
    pub(crate) fn new(
        cx: &mut JSContext,
        element: &Element,
        attribute: &'static str,
    ) -> DomRoot<SVGAnimatedTransformList> {
        let base_val = SVGTransformList::new(cx, element, attribute);
        reflect_dom_object(
            cx,
            Box::new(SVGAnimatedTransformList {
                reflector_: Reflector::new(),
                base_val: Dom::from_ref(&*base_val),
            }),
            &*element.global(),
        )
    }
}

impl SVGAnimatedTransformListMethods<crate::DomTypeHolder> for SVGAnimatedTransformList {
    fn BaseVal(&self) -> DomRoot<SVGTransformList> {
        DomRoot::from_ref(&*self.base_val)
    }

    fn AnimVal(&self) -> DomRoot<SVGTransformList> {
        DomRoot::from_ref(&*self.base_val)
    }
}
