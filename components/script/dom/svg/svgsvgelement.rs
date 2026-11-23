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
use net_traits::image_cache::ImageCacheResult;
use net_traits::request::RequestId;
use net_traits::{
    FetchMetadata, FetchResponseMsg, Metadata, ResourceFetchTiming, ResourceTimingType,
};
use rustc_hash::FxHasher;
use servo_url::ServoUrl;
use style::attr::{AttrValue, parse_double};
use style::parser::ParserContext;
use style::str::char_is_whitespace;
use style::stylesheets::Origin;
use style::values::specified::LengthPercentage;
use style_traits::ParsingMode;
use uuid::Uuid;
use xml5ever::serialize::TraversalScope;

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::SVGSVGElementBinding::SVGSVGElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, LayoutDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::console::Console;
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{CloneChildrenFlag, Node, NodeDamage, NodeTraits, UnbindContext};
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;
use crate::dom::svg::svgtransform::SVGTransform;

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

    pub(crate) fn serialize_and_cache_subtree(&self, cx: &mut js::context::JSContext) {
        self.needs_serialization.set(false);
        let new_url = self.serialize_subtree(cx);
        let mut current = self.cached_serialized_data_url.borrow_mut();
        let is_new = |url: &ServoUrl| matches!(&new_url, Some(Ok(new)) if new == url);
        if let Some(Ok(old)) = &*current {
            if is_new(old) {
                return;
            }
            let old_previous = self.previous_data_url.borrow_mut().replace(old.clone());
            if let Some(old_previous) = old_previous.filter(|url| !is_new(url)) {
                self.evict_serialization(&old_previous);
            }
        }
        *current = Some(new_url.unwrap_or(Err(())));
    }

    fn serialize_subtree(&self, cx: &mut js::context::JSContext) -> Option<Result<ServoUrl, ()>> {
        let has_use_element = self
            .upcast::<Node>()
            .traverse_preorder(ShadowIncluding::No)
            .any(|node| {
                node.downcast::<Element>()
                    .is_some_and(|element| element.local_name() == &local_name!("use"))
            });
        if !has_use_element {
            // Only `<use>` needs the clone (to inline what it references).
            return self.to_image_url(
                self.upcast::<Node>()
                    .xml_serialize(TraversalScope::IncludeNode),
            );
        }
        let document_fragment = self.owner_document().CreateDocumentFragment(cx);
        let cloned_node = Node::clone(
            cx,
            self.upcast(),
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        if document_fragment
            .upcast::<Node>()
            .AppendChild(cx, &cloned_node)
            .is_err()
        {
            error!("Unable to clone SVG tree");
            return Some(Err(()));
        }

        self.process_use_elements(cx, &cloned_node);

        self.to_image_url(cloned_node.xml_serialize(TraversalScope::IncludeNode))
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
        self.upcast::<Node>().dirty(no_gc, NodeDamage::Other);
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

    fn process_use_elements(&self, cx: &mut JSContext, root_node: &Node) {
        for node in root_node.traverse_preorder(ShadowIncluding::No) {
            if let Some(element) = node.downcast::<Element>() &&
                element.local_name() == &local_name!("use")
            {
                self.process_single_use_element(cx, element, root_node)
            }
        }
    }

    fn process_single_use_element(
        &self,
        cx: &mut JSContext,
        use_element: &Element,
        root_node: &Node,
    ) {
        let href = use_element.get_string_attribute(&local_name!("href"));
        let Some(id_string) = href.str().strip_prefix("#").map(DOMString::from) else {
            return;
        };

        let document = self.upcast::<Node>().owner_doc();
        let Some(referenced_element) = document.GetElementById(cx, id_string) else {
            return;
        };
        let referenced_node = referenced_element.upcast::<Node>();

        // Don't use this node if it doesn't have an `<svg>` ancestor.
        if !referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| ancestor.is::<SVGSVGElement>())
        {
            return;
        };

        // Don't use this node if it already exists within the same `<svg>` element.
        if referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| *ancestor == self.upcast())
        {
            return;
        };

        let cloned_node = Node::clone(
            cx,
            referenced_node,
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        let _ = root_node.AppendChild(cx, &cloned_node);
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
        self.upcast::<Node>().dirty(no_gc, NodeDamage::Other);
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
        self.upcast::<Node>().dirty(cx.no_gc(), NodeDamage::Other);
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
