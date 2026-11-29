/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::hash::{Hash, Hasher};

use atomic_refcell::AtomicRefCell;
use cssparser::Parser;
use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use layout_api::SVGElementData;
use markup5ever::serialize::{Serialize, Serializer};
use net_traits::image_cache::{ImageCacheResult, ImageOrMetadataAvailable};
use net_traits::request::RequestId;
use net_traits::{
    FetchMetadata, FetchResponseMsg, Metadata, ResourceFetchTiming, ResourceTimingType,
};
use rustc_hash::FxHasher;
use servo_arc::Arc as ServoArc;
use servo_url::ServoUrl;
use std::io;
use style::attr::{AttrValue, parse_double};
use style::parser::ParserContext;
use style::properties::{ComputedValues, LonghandId, PropertyDeclarationId, style_structs};
use style::str::char_is_whitespace;
use style::stylesheets::Origin;
use style::values::specified::LengthPercentage;
use style_traits::ParsingMode;
use uuid::Uuid;
use xml5ever::QualName;
use xml5ever::serialize::{self as xml_serialize, TraversalScope};

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::SVGSVGElementBinding::SVGSVGElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, LayoutDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::characterdata::CharacterData;
use crate::dom::console::Console;
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{Node, NodeDamage, NodeTraits, UnbindContext};
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;
use crate::dom::svg::svgtransform::SVGTransform;
use crate::dom::text::Text;

#[dom_struct]
pub(crate) struct SVGSVGElement {
    svggraphicselement: SVGGraphicsElement,
    #[no_trace]
    uuid: Uuid,
    viewbox_ratio: Cell<Option<f32>>,
    // The URL under which the image cache holds the serialized subtree rooted at this
    // element (see `to_image_url`). This is cached to avoid recomputation on each layout.
    #[no_trace]
    cached_serialized_data_url: AtomicRefCell<Option<Result<ServoUrl, ()>>>,
    // The serialization before `cached_serialized_data_url`. Layout paints it while the
    // newer one is still being fetched and decoded, so a mutated SVG does not blank out.
    #[no_trace]
    previous_data_url: AtomicRefCell<Option<ServoUrl>>,
    // The subtree changed since `cached_serialized_data_url` was made.
    needs_serialization: Cell<bool>,
}

impl SVGSVGElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGSVGElement {
        SVGSVGElement {
            svggraphicselement: SVGGraphicsElement::new_inherited(local_name, prefix, document),
            uuid: Uuid::new_v4(),
            viewbox_ratio: Default::default(),
            cached_serialized_data_url: Default::default(),
            previous_data_url: Default::default(),
            needs_serialization: Default::default(),
        }
    }

    #[cfg_attr(crown, allow(crown::unrooted_must_root))]
    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGSVGElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(SVGSVGElement::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }

    /// Returns whether the serialization changed. Layout also asks for one when a descendant
    /// was restyled, which may happen while the current serialization is still being decoded:
    /// serializing then would evict the one being painted, so it waits for the next layout.
    pub(crate) fn serialize_and_cache_subtree(&self, cx: &mut js::context::JSContext) -> bool {
        if let Some(Ok(url)) = &*self.cached_serialized_data_url.borrow() &&
            self.serialization_is_loading(url)
        {
            self.defer_serialization();
            return false;
        }
        self.needs_serialization.set(false);
        let new_url = self.serialize_subtree(cx);
        let mut current = self.cached_serialized_data_url.borrow_mut();
        let is_new = |url: &ServoUrl| matches!(&new_url, Some(Ok(new)) if new == url);
        if let Some(Ok(old)) = &*current {
            if is_new(old) {
                return false;
            }
            let old_previous = self.previous_data_url.borrow_mut().replace(old.clone());
            if let Some(old_previous) = old_previous.filter(|url| !is_new(url)) {
                self.evict_serialization(&old_previous);
            }
        }
        *current = Some(new_url.unwrap_or(Err(())));
        true
    }

    fn serialization_is_loading(&self, url: &ServoUrl) -> bool {
        let window = self.owner_window();
        matches!(
            window
                .image_cache()
                .get_cached_image_status(url.clone(), window.origin().immutable(), None),
            ImageCacheResult::Pending(_) |
                ImageCacheResult::Available(ImageOrMetadataAvailable::MetadataAvailable(..))
        )
    }

    /// A serialization layout asked for has to wait; the next layout that rebuilds this
    /// element's box (after the pending load or rasterization) asks again.
    pub(crate) fn defer_serialization(&self) {
        self.needs_serialization.set(true);
    }

    fn serialize_subtree(&self, cx: &mut js::context::JSContext) -> Option<Result<ServoUrl, ()>> {
        // `<use>` elements that reference content in another `<svg>`: the referenced elements
        // are written at the end of the serialization so that they resolve.
        let used = self
            .upcast::<Node>()
            .traverse_preorder(ShadowIncluding::No)
            .filter_map(DomRoot::downcast::<Element>)
            .filter(|element| element.local_name() == &local_name!("use"))
            .filter_map(|use_element| self.referenced_element(cx, &use_element))
            .collect();
        let mut writer = vec![];
        let serialized = xml_serialize::serialize(
            &mut writer,
            &StyledSvgSerialize { root: self, used },
            xml_serialize::SerializeOpts {
                traversal_scope: TraversalScope::IncludeNode,
            },
        );
        self.to_image_url(
            serialized
                .ok()
                .and_then(|()| String::from_utf8(writer).ok())
                .map(DOMString::from)
                .ok_or(()),
        )
    }

    /// Hands the serialized subtree to the image cache under a short URL naming this element
    /// and a hash of the source, and returns that URL. Encoding the source into a `data:` URL
    /// (base64, URL parsing, and decoding it again in fetch) cost about as much as serializing.
    /// Should the URL ever be fetched instead, it is an empty SVG.
    fn to_image_url<E>(&self, xml_source: Result<DOMString, E>) -> Option<Result<ServoUrl, ()>> {
        let Ok(xml_source) = xml_source else {
            return Some(Err(()));
        };
        let xml_source: String = xml_source.into();
        let mut hasher = FxHasher::default();
        xml_source.hash(&mut hasher);
        let url = ServoUrl::parse(&format!(
            "data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' id='inline-{}-{:x}'/>",
            self.uuid,
            hasher.finish()
        ))
        .ok()?;

        // A change undone (a `:hover` ending, a class toggled back) serializes to the previous
        // URL, whose decoded image the image cache dropped when the newer one was rasterized:
        // load it again rather than reuse the stale entry, which would paint nothing.
        let previous = self.previous_data_url.borrow().clone();
        if previous.as_ref() == Some(&url) {
            self.evict_serialization(&url);
        }

        let window = self.owner_window();
        let image_cache = window.image_cache();
        if let ImageCacheResult::ReadyForRequest(id) =
            image_cache.get_cached_image_status(url.clone(), window.origin().immutable(), None)
        {
            let request_id = RequestId::default();
            let mut metadata = Metadata::default(url.clone());
            metadata.set_content_type(Some(&mime::IMAGE_SVG));
            image_cache.notify_pending_response(
                id,
                FetchResponseMsg::ProcessResponse(
                    request_id,
                    Ok(FetchMetadata::Unfiltered(metadata)),
                ),
            );
            image_cache.notify_pending_response(
                id,
                FetchResponseMsg::ProcessResponseChunk(request_id, xml_source.into_bytes().into()),
            );
            image_cache.notify_pending_response(
                id,
                FetchResponseMsg::ProcessResponseEOF(
                    request_id,
                    Ok(()),
                    ResourceFetchTiming::new(ResourceTimingType::None),
                ),
            );
        }
        Some(Ok(url))
    }

    /// Called when this element's subtree changed in a way that may change its rendering.
    /// Keeps the current rendering until layout asks for and gets a new serialization.
    pub(crate) fn subtree_mutated(&self, no_gc: &NoGC) {
        if self.needs_serialization.replace(true) {
            return;
        }
        self.upcast::<Node>().dirty(no_gc, NodeDamage::Box);
    }

    fn evict_serialization(&self, url: &ServoUrl) {
        let owner_window = self.owner_window();
        owner_window.layout_mut().remove_cached_image(url);
        owner_window.image_cache().evict_completed_image(
            url,
            owner_window.origin().immutable(),
            &None,
        );
    }

    /// The element a `<use>` in this `<svg>` references, when it lies in another `<svg>`.
    fn referenced_element(
        &self,
        cx: &mut JSContext,
        use_element: &Element,
    ) -> Option<DomRoot<Element>> {
        let href = use_element.get_string_attribute(&local_name!("href"));
        let id_string = href.str().strip_prefix("#").map(DOMString::from)?;

        let document = self.upcast::<Node>().owner_doc();
        let referenced_element = document.GetElementById(cx, id_string)?;
        let referenced_node = referenced_element.upcast::<Node>();

        // Don't use this node if it doesn't have an `<svg>` ancestor.
        if !referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| ancestor.is::<SVGSVGElement>())
        {
            return None;
        };

        // Don't use this node if it already exists within the same `<svg>` element.
        if referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| *ancestor == self.upcast())
        {
            return None;
        };
        Some(referenced_element)
    }

    fn invalidate_cached_serialized_subtree_and_rasterization_result(&self, no_gc: &NoGC) {
        let owner_window = self.owner_window();
        owner_window
            .image_cache()
            .evict_rasterized_image(&self.uuid);
        if let Some(Ok(url)) = self.cached_serialized_data_url.borrow_mut().take() {
            self.evict_serialization(&url);
        }
        if let Some(url) = self.previous_data_url.borrow_mut().take() {
            self.evict_serialization(&url);
        }
        self.needs_serialization.set(false);
        self.upcast::<Node>().dirty(no_gc, NodeDamage::Box);
    }

    /// <https://www.w3.org/TR/SVG11/coords.html#ViewBoxAttribute>
    pub fn ratio_from_view_box(&self, view_box: Option<&DOMString>) -> Option<f32> {
        let view_box = view_box?;

        let view_box_str = view_box.str();
        let mut iter = view_box_str
            .split(|c| char_is_whitespace(c) || c == ',')
            .filter(|part| !part.is_empty());
        let _min_x = iter.next().and_then(|string| parse_double(string).ok())?;
        let _min_y = iter.next().and_then(|string| parse_double(string).ok())?;

        let width = iter.next().and_then(|string| parse_double(string).ok())?;
        if width == 0f64 {
            return None;
        }
        let height = iter.next().and_then(|string| parse_double(string).ok())?;
        if height == 0f64 {
            return None;
        }
        if width < 0f64 || height < 0f64 {
            Console::error_to_console(
                &self.global(),
                "ViewBox does not have valid dimension".into(),
            );
            return None;
        }

        if iter.next().is_none() {
            Some(width as f32 / height as f32)
        } else {
            None
        }
    }
}

impl<'dom> LayoutDom<'dom, SVGSVGElement> {
    pub(crate) fn data(self) -> SVGElementData<'dom> {
        let svg_id = self.unsafe_get().uuid;
        let element = self.upcast::<Element>();
        let width = element.get_attr_for_layout(&ns!(), &local_name!("width"));
        let height = element.get_attr_for_layout(&ns!(), &local_name!("height"));
        let view_box_ratio = self.unsafe_get().viewbox_ratio.get();
        SVGElementData {
            source: self
                .unsafe_get()
                .cached_serialized_data_url
                .borrow()
                .clone(),
            previous_source: self.unsafe_get().previous_data_url.borrow().clone(),
            needs_serialization: self.unsafe_get().needs_serialization.get(),
            width,
            height,
            view_box_ratio,
            svg_id,
        }
    }
}

impl VirtualMethods for SVGSVGElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut js::context::JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);
        // `subtree_mutated` dirties only once per serialization, but this element's own
        // attributes (width, height, viewBox) also change its box.
        self.upcast::<Node>().dirty(cx.no_gc(), NodeDamage::Box);
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        match attr.local_name() {
            &local_name!("width") | &local_name!("height") => true,
            _ => self
                .super_type()
                .unwrap()
                .attribute_affects_presentational_hints(attr),
        }
    }

    fn parse_plain_attribute(&self, name: &LocalName, value: DOMString) -> AttrValue {
        match *name {
            local_name!("width") | local_name!("height") => {
                let value = &value.str();
                let parser = &mut Parser::new(value);
                let doc = self.owner_document();
                let url = doc.url().into_url().into();
                let context = ParserContext::new(
                    Origin::Author,
                    &url,
                    None,
                    ParsingMode::ALLOW_UNITLESS_LENGTH,
                    doc.quirks_mode(),
                    /* namespaces = */ Default::default(),
                    None,
                    None,
                    /* attr_taint = */ Default::default(),
                );
                let val = LengthPercentage::parse_quirky(
                    &context,
                    parser,
                    style::values::specified::AllowQuirks::Always,
                );
                AttrValue::LengthPercentage(value.to_string(), val.ok())
            },

            local_name!("viewBox") => {
                let viewbox_ratio = self.ratio_from_view_box(Some(&value));
                self.viewbox_ratio.set(viewbox_ratio);
                self.super_type()
                    .unwrap()
                    .parse_plain_attribute(name, value)
            },
            _ => self
                .super_type()
                .unwrap()
                .parse_plain_attribute(name, value),
        }
    }

    fn unbind_from_tree(&self, cx: &mut js::context::JSContext, context: &UnbindContext<'_>) {
        if let Some(s) = self.super_type() {
            s.unbind_from_tree(cx, context);
        }

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }
}

impl SVGSVGElementMethods<crate::DomTypeHolder> for SVGSVGElement {
    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__createSVGTransform>
    fn CreateSVGTransform(&self, cx: &mut JSContext) -> DomRoot<SVGTransform> {
        SVGTransform::new(cx, &self.global())
    }
}

/// Serializes an inline `<svg>` for resvg, which does not see the page's CSS: each element's
/// computed SVG presentation properties are written into its `style` attribute.
struct StyledSvgSerialize<'a> {
    root: &'a SVGSVGElement,
    /// Elements referenced by `<use>` from outside this `<svg>`.
    used: Vec<DomRoot<Element>>,
}

/// Inherited properties resvg reads. An element gets one only where it differs from its parent's
/// value, so presentation attributes (which Servo does not map into the computed style) keep
/// winning over plain inheritance, as they do in the cascade.
const INHERITED_SVG_PROPERTIES: &[LonghandId] = &[
    LonghandId::Fill,
    LonghandId::FillOpacity,
    LonghandId::FillRule,
    LonghandId::Stroke,
    LonghandId::StrokeWidth,
    LonghandId::StrokeOpacity,
    LonghandId::StrokeLinecap,
    LonghandId::StrokeLinejoin,
    LonghandId::StrokeDasharray,
    LonghandId::StrokeDashoffset,
    LonghandId::StrokeMiterlimit,
    LonghandId::Visibility,
    LonghandId::FontStyle,
    LonghandId::FontWeight,
];

/// Properties the root always gets: resvg has no surrounding page to inherit them from.
const ROOT_PROPERTIES: &[LonghandId] = &[
    LonghandId::Color,
    LonghandId::FontFamily,
    LonghandId::FontSize,
];

/// Non-inherited properties, written where they differ from the initial value.
const RESET_SVG_PROPERTIES: &[LonghandId] = &[LonghandId::Opacity];

thread_local! {
    static INITIAL_VALUES: ServoArc<ComputedValues> =
        ComputedValues::initial_values_with_font_override(style_structs::Font::initial_values());
}

fn computed_string(style: &ComputedValues, id: LonghandId) -> String {
    let value = style.computed_value_to_string(PropertyDeclarationId::Longhand(id));
    // Paint servers resolve to absolute URLs; resvg only finds them as same-document fragments.
    match value.strip_prefix("url(\"") {
        Some(url) => match url.split_once('#') {
            Some((_, rest)) => {
                let (fragment, fallback) = rest.split_once("\")").unwrap_or((rest, ""));
                format!("url(#{fragment}){fallback}")
            },
            None => value,
        },
        None => value,
    }
}

/// Appends `element`'s computed SVG properties to `declarations`. `parent` is the style the
/// element inherits from in the serialization; `None` for its root.
fn append_svg_declarations(
    style: &ComputedValues,
    parent: Option<&ComputedValues>,
    is_container: bool,
    declarations: &mut String,
) {
    let mut push = |id: LonghandId, value: String| {
        if !declarations.is_empty() && !declarations.trim_end().ends_with(';') {
            declarations.push(';');
        }
        declarations.push_str(id.name());
        declarations.push(':');
        declarations.push_str(&value);
    };
    INITIAL_VALUES.with(|initial| {
        let reference = parent.unwrap_or(initial);
        let unchanged = parent.is_some_and(|parent| {
            std::ptr::eq(style.get_inherited_svg(), parent.get_inherited_svg())
                && std::ptr::eq(style.get_inherited_box(), parent.get_inherited_box())
                && std::ptr::eq(style.get_inherited_text(), parent.get_inherited_text())
                && std::ptr::eq(style.get_font(), parent.get_font())
        });
        if !unchanged {
            for &id in INHERITED_SVG_PROPERTIES {
                let value = computed_string(style, id);
                if value != computed_string(reference, id) {
                    push(id, value);
                }
            }
            for &id in ROOT_PROPERTIES {
                let value = computed_string(style, id);
                if parent.is_none_or(|parent| value != computed_string(parent, id)) {
                    push(id, value);
                }
            }
        }
        // The root's own opacity is painted by its CSS box; writing it here as well would
        // apply it twice, and from a serialization that a style-only change never refreshes.
        for &id in RESET_SVG_PROPERTIES.iter().filter(|_| parent.is_some()) {
            let value = computed_string(style, id);
            if value != computed_string(initial, id) {
                push(id, value);
            }
        }
        // The never-rendered containers (`<defs>`, `<symbol>`, gradients...) are `display:
        // none` in the user agent style sheet, but resvg must still find their content.
        if style.get_box().display.is_none() && !is_container {
            push(LonghandId::Display, "none".into());
        }
    });
}

impl StyledSvgSerialize<'_> {
    fn serialize_element<S: Serializer>(
        &self,
        serializer: &mut S,
        element: &Element,
        parent: Option<&ComputedValues>,
        is_root: bool,
    ) -> io::Result<()> {
        let name = QualName::new(
            None,
            element.namespace().clone(),
            element.local_name().clone(),
        );
        let style_name = QualName::new(None, ns!(), local_name!("style"));
        // The root's style attribute is already in its computed style, and its opacity is
        // painted by its CSS box.
        let mut declarations = if is_root {
            String::new()
        } else {
            element.get_string_attribute(&local_name!("style")).to_string()
        };
        let style = element.style_without_reflow();
        if let Some(style) = &style {
            let is_container = matches!(
                *element.local_name(),
                local_name!("clipPath")
                    | local_name!("defs")
                    | local_name!("linearGradient")
                    | local_name!("marker")
                    | local_name!("mask")
                    | local_name!("pattern")
                    | local_name!("radialGradient")
                    | local_name!("symbol")
            );
            append_svg_declarations(style, parent, is_container, &mut declarations);
        }
        let mut attributes: Vec<(QualName, String)> = element
            .attrs()
            .borrow()
            .iter()
            .map(|attr| {
                let name = QualName::new(None, attr.namespace().clone(), attr.local_name().clone());
                (name, String::from(&**attr.value()))
            })
            .filter(|(name, _)| *name != style_name)
            .collect();
        if !declarations.is_empty() {
            attributes.push((style_name, declarations));
        }
        serializer.start_elem(
            name.clone(),
            attributes
                .iter()
                .map(|(name, value)| (name, value.as_str())),
        )?;

        let children_parent = style.as_deref().or(parent);
        for child in element.upcast::<Node>().children() {
            if let Some(child) = child.downcast::<Element>() {
                self.serialize_element(serializer, child, children_parent, false)?;
            } else if let Some(text) = child.downcast::<Text>() {
                serializer.write_text(&text.upcast::<CharacterData>().data())?;
            }
        }
        if is_root {
            for used in &self.used {
                let parent = used
                    .upcast::<Node>()
                    .GetParentElement()
                    .and_then(|parent| parent.style_without_reflow());
                self.serialize_element(serializer, used, parent.as_deref(), false)?;
            }
        }
        serializer.end_elem(name)
    }
}

impl Serialize for StyledSvgSerialize<'_> {
    fn serialize<S: Serializer>(
        &self,
        serializer: &mut S,
        _traversal_scope: TraversalScope,
    ) -> io::Result<()> {
        self.serialize_element(serializer, self.root.upcast(), None, true)
    }
}
