/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name};
use js::context::JSContext;
use kurbo::{BezPath, Circle, Ellipse, Line, ParamCurve, ParamCurveArclen, Point, Rect, RoundedRect, Shape};
use stylo_dom::ElementState;

use crate::dom::bindings::codegen::Bindings::SVGGeometryElementBinding::SVGGeometryElementMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::geometry::dompoint::DOMPoint;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;

#[dom_struct]
pub(crate) struct SVGGeometryElement {
    svggraphicselement: SVGGraphicsElement,
}

impl SVGGeometryElement {
    pub(crate) fn new_inherited(
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGGeometryElement {
        SVGGeometryElement::new_inherited_with_state(
            ElementState::empty(),
            tag_name,
            prefix,
            document,
        )
    }

    pub(crate) fn new_inherited_with_state(
        state: ElementState,
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGGeometryElement {
        SVGGeometryElement {
            svggraphicselement: SVGGraphicsElement::new_inherited_with_state(
                state, tag_name, prefix, document,
            ),
        }
    }
}

/// Arc length tolerance, in user units.
const ACCURACY: f64 = 1e-3;

impl SVGGeometryElement {
    // ponytail: geometry comes from presentation attributes only, with plain numbers or `px`.
    // The CSS `d`/`r`/... properties, percentages and other units read as 0.
    fn number(&self, name: &LocalName) -> f64 {
        let value = self.upcast::<Element>().get_string_attribute(name);
        let value = value.str();
        let value = value.trim();
        value
            .strip_suffix("px")
            .unwrap_or(value)
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .unwrap_or(0.)
    }

    fn points(&self, close: bool) -> BezPath {
        let value = self
            .upcast::<Element>()
            .get_string_attribute(&local_name!("points"));
        let numbers: Vec<f64> = value
            .str()
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|part| !part.is_empty())
            .map_while(|part| part.parse().ok())
            .collect();
        let mut path = BezPath::new();
        for (index, pair) in numbers.chunks_exact(2).enumerate() {
            let point = Point::new(pair[0], pair[1]);
            if index == 0 {
                path.move_to(point);
            } else {
                path.line_to(point);
            }
        }
        if close && !path.elements().is_empty() {
            path.close_path();
        }
        path
    }

    /// The element's path, in user units, per <https://svgwg.org/svg2-draft/shapes.html>.
    fn path(&self) -> BezPath {
        let number = |name| self.number(&name);
        match *self.upcast::<Element>().local_name() {
            local_name!("path") => {
                let d = self.upcast::<Element>().get_string_attribute(&local_name!("d"));
                BezPath::from_svg(&d.str()).unwrap_or_default()
            },
            local_name!("rect") => {
                let (width, height) = (number(local_name!("width")), number(local_name!("height")));
                if width <= 0. || height <= 0. {
                    return BezPath::new();
                }
                let rect = Rect::from_origin_size(
                    (number(local_name!("x")), number(local_name!("y"))),
                    (width, height),
                );
                let (rx, ry) = (number(local_name!("rx")), number(local_name!("ry")));
                let radius = if rx > 0. { rx } else { ry }.min(width / 2.).min(height / 2.);
                if radius > 0. {
                    RoundedRect::from_rect(rect, radius).to_path(ACCURACY)
                } else {
                    rect.to_path(ACCURACY)
                }
            },
            local_name!("circle") => {
                let r = number(local_name!("r"));
                if r <= 0. {
                    return BezPath::new();
                }
                Circle::new((number(local_name!("cx")), number(local_name!("cy"))), r)
                    .to_path(ACCURACY)
            },
            local_name!("ellipse") => {
                let (rx, ry) = (number(local_name!("rx")), number(local_name!("ry")));
                if rx <= 0. || ry <= 0. {
                    return BezPath::new();
                }
                Ellipse::new((number(local_name!("cx")), number(local_name!("cy"))), (rx, ry), 0.)
                    .to_path(ACCURACY)
            },
            local_name!("line") => Line::new(
                (number(local_name!("x1")), number(local_name!("y1"))),
                (number(local_name!("x2")), number(local_name!("y2"))),
            )
            .to_path(ACCURACY),
            local_name!("polyline") => self.points(false),
            local_name!("polygon") => self.points(true),
            _ => BezPath::new(),
        }
    }
}

impl SVGGeometryElementMethods<crate::DomTypeHolder> for SVGGeometryElement {
    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGeometryElement__getTotalLength>
    fn GetTotalLength(&self) -> Finite<f32> {
        let length = self
            .path()
            .segments()
            .fold(0., |length, segment| length + segment.arclen(ACCURACY));
        Finite::wrap(length as f32)
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGeometryElement__getPointAtLength>
    fn GetPointAtLength(
        &self,
        cx: &mut JSContext,
        distance: Finite<f32>,
    ) -> Fallible<DomRoot<DOMPoint>> {
        let path = self.path();
        let Some(start) = path.elements().first().and_then(|element| element.end_point()) else {
            return Err(Error::InvalidState(None));
        };
        // The distance is clamped to [0, length].
        let mut remaining = (*distance as f64).max(0.);
        let mut point = start;
        for segment in path.segments() {
            let length = segment.arclen(ACCURACY);
            if remaining <= length {
                point = segment.eval(segment.inv_arclen(remaining, ACCURACY));
                break;
            }
            remaining -= length;
            point = segment.end();
        }
        Ok(DOMPoint::new(
            cx,
            &self.global(),
            point.x,
            point.y,
            0.,
            1.,
        ))
    }
}

impl VirtualMethods for SVGGeometryElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }
}
