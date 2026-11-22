/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{local_name, ns};
use js::context::{JSContext, NoGC};
use script_bindings::reflector::{Reflector, reflect_dom_object};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::HTMLAllCollectionBinding::HTMLAllCollectionMethods;
use crate::dom::bindings::codegen::Bindings::HTMLCollectionBinding::HTMLCollectionMethods;
use crate::dom::bindings::codegen::UnionTypes::HTMLCollectionOrElement;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::html::htmlcollection::{CollectionFilter, HTMLCollection};
use crate::dom::node::Node;
use crate::dom::window::Window;

/// `document.all`: <https://html.spec.whatwg.org/multipage/#the-htmlallcollection-interface>
#[dom_struct]
pub(crate) struct HTMLAllCollection {
    reflector_: Reflector,
    /// Every element of the document, in tree order.
    elements: Dom<HTMLCollection>,
}

/// <https://html.spec.whatwg.org/multipage/#all-named-elements>
fn is_all_named_element(element: &Element) -> bool {
    element.namespace() == &ns!(html) &&
        matches!(
            *element.local_name(),
            local_name!("a") |
                local_name!("button") |
                local_name!("embed") |
                local_name!("form") |
                local_name!("frame") |
                local_name!("frameset") |
                local_name!("iframe") |
                local_name!("img") |
                local_name!("input") |
                local_name!("map") |
                local_name!("meta") |
                local_name!("object") |
                local_name!("select") |
                local_name!("textarea")
        )
}

/// Whether `element` matches `name` for `namedItem`: its id, or the name attribute of an
/// "all"-named element.
fn matches_name(element: &Element, name: &Atom) -> bool {
    element.get_id().is_some_and(|id| id == *name) ||
        (is_all_named_element(element) && element.get_name().is_some_and(|n| n == *name))
}

#[derive(JSTraceable, MallocSizeOf)]
struct NamedFilter(#[no_trace] Atom);

impl CollectionFilter for NamedFilter {
    fn filter(&self, element: &Element, _root: &Node) -> bool {
        matches_name(element, &self.0)
    }
}

impl HTMLAllCollection {
    fn new_inherited(elements: &HTMLCollection) -> Self {
        Self {
            reflector_: Reflector::new(),
            elements: Dom::from_ref(elements),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, window: &Window, document: &Node) -> DomRoot<Self> {
        let elements = HTMLCollection::new_with_filter_fn(cx, window, document, |_, _| true);
        reflect_dom_object(cx, Box::new(Self::new_inherited(&elements)), window)
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-get-all-named>
    fn get_all_named(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        if name.is_empty() {
            return None;
        }
        let name = Atom::from(name);
        let (first, several) = {
            let mut matches = self
                .elements
                .elements_iter(cx.no_gc())
                .filter(|element| matches_name(element, &name));
            let first = matches.next()?.as_rooted();
            (first, matches.next().is_some())
        };
        if !several {
            return Some(HTMLCollectionOrElement::Element(first));
        }
        let root = self.elements.root_node();
        let collection = HTMLCollection::new(
            cx,
            &root.owner_doc().window(),
            &root,
            Box::new(NamedFilter(name)),
        );
        Some(HTMLCollectionOrElement::HTMLCollection(collection))
    }
}

impl HTMLAllCollectionMethods<crate::DomTypeHolder> for HTMLAllCollection {
    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-length>
    fn Length(&self, cx: &JSContext) -> u32 {
        self.elements.Length(cx)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-item>
    fn IndexedGetter(&self, cx: &JSContext, index: u32) -> Option<DomRoot<Element>> {
        self.elements.Item(cx, index)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-nameditem>
    fn NamedGetter(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        self.get_all_named(cx, name)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-nameditem>
    fn NamedItem(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        self.get_all_named(cx, name)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-item>
    fn Item(
        &self,
        cx: &mut JSContext,
        name_or_index: Option<DOMString>,
    ) -> Option<HTMLCollectionOrElement> {
        let name_or_index = name_or_index?;
        // An array index: https://tc39.es/ecma262/#array-index
        let text = name_or_index.to_string();
        if let Ok(index) = text.parse::<u32>() &&
            index != u32::MAX &&
            index.to_string() == text
        {
            return self
                .elements
                .Item(cx, index)
                .map(HTMLCollectionOrElement::Element);
        }
        self.get_all_named(cx, name_or_index)
    }

    fn SupportedPropertyNames(&self, no_gc: &NoGC) -> Vec<DOMString> {
        let mut names: Vec<DOMString> = vec![];
        for element in self.elements.elements_iter(no_gc) {
            if let Some(id) = element.get_id() &&
                !id.is_empty()
            {
                let id = DOMString::from(&*id);
                if !names.contains(&id) {
                    names.push(id);
                }
            }
            if is_all_named_element(&element) &&
                let Some(name) = element.get_name() &&
                !name.is_empty()
            {
                let name = DOMString::from(&*name);
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        names
    }
}
