/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::SVGTransformBinding::{
    SVGTransformConstants, SVGTransformMethods,
};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;

/// <https://svgwg.org/svg2-draft/coords.html#InterfaceSVGTransform>
///
/// ponytail: no `matrix` attribute and no `setMatrix()`; a transform keeps the arguments of its
/// last `set*()` call, which is all serialization needs. Add a DOMMatrix view when a page needs it.
#[dom_struct]
pub(crate) struct SVGTransform {
    reflector_: Reflector,
    kind: Cell<u16>,
    angle: Cell<f32>,
    args: Cell<(f32, f32)>,
}

impl SVGTransform {
    /// A new identity transform of type `SVG_TRANSFORM_MATRIX`.
    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<SVGTransform> {
        reflect_dom_object(
            cx,
            Box::new(SVGTransform {
                reflector_: Reflector::new(),
                kind: Cell::new(SVGTransformConstants::SVG_TRANSFORM_MATRIX),
                angle: Cell::new(0.),
                args: Cell::new((0., 0.)),
            }),
            global,
        )
    }

    /// The transform as it appears in a `transform` attribute.
    pub(crate) fn serialize(&self) -> String {
        let (a, b) = self.args.get();
        let angle = self.angle.get();
        match self.kind.get() {
            SVGTransformConstants::SVG_TRANSFORM_TRANSLATE => format!("translate({a} {b})"),
            SVGTransformConstants::SVG_TRANSFORM_SCALE => format!("scale({a} {b})"),
            SVGTransformConstants::SVG_TRANSFORM_ROTATE => format!("rotate({angle} {a} {b})"),
            SVGTransformConstants::SVG_TRANSFORM_SKEWX => format!("skewX({angle})"),
            SVGTransformConstants::SVG_TRANSFORM_SKEWY => format!("skewY({angle})"),
            _ => "matrix(1 0 0 1 0 0)".to_owned(),
        }
    }

    fn set(&self, kind: u16, angle: f32, args: (f32, f32)) {
        self.kind.set(kind);
        self.angle.set(angle);
        self.args.set(args);
    }
}

impl SVGTransformMethods<crate::DomTypeHolder> for SVGTransform {
    fn Type(&self) -> u16 {
        self.kind.get()
    }

    fn Angle(&self) -> Finite<f32> {
        Finite::wrap(self.angle.get())
    }

    fn SetTranslate(&self, tx: Finite<f32>, ty: Finite<f32>) {
        self.set(SVGTransformConstants::SVG_TRANSFORM_TRANSLATE, 0., (*tx, *ty));
    }

    fn SetScale(&self, sx: Finite<f32>, sy: Finite<f32>) {
        self.set(SVGTransformConstants::SVG_TRANSFORM_SCALE, 0., (*sx, *sy));
    }

    fn SetRotate(&self, angle: Finite<f32>, cx: Finite<f32>, cy: Finite<f32>) {
        self.set(SVGTransformConstants::SVG_TRANSFORM_ROTATE, *angle, (*cx, *cy));
    }

    fn SetSkewX(&self, angle: Finite<f32>) {
        self.set(SVGTransformConstants::SVG_TRANSFORM_SKEWX, *angle, (0., 0.));
    }

    fn SetSkewY(&self, angle: Finite<f32>) {
        self.set(SVGTransformConstants::SVG_TRANSFORM_SKEWY, *angle, (0., 0.));
    }
}
