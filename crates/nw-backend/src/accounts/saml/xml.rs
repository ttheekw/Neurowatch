//! Reading SAML XML safely: no DTD, no entities, bounded size and depth,
//! IDs that are unique in the whole document, and element text read whole.
//!
//! - **No DTD or entities.** A document holding `<!DOCTYPE` or `<!ENTITY`
//!   anywhere is refused before it is parsed (XXE, entity expansion), and the
//!   parser is told to refuse a DTD too.
//! - **Bounded.** At most [`MAX_XML`] bytes, [`MAX_NODES`] nodes and
//!   [`MAX_DEPTH`] levels, so nothing a sender writes makes the recorder run
//!   out of memory or stack.
//! - **IDs.** [`IdIndex`] maps every `ID`, `Id` and `id` attribute of the
//!   document to its element, and refuses a document where one value is
//!   given twice (XML Signature Wrapping relies on duplicates).
//! - **Text.** [`text_of`] reads all of an element's text, refusing one with
//!   child elements, so a comment inside a value (`ann@example.com<!---->.evil`)
//!   can never cut what is read short of what was signed.

use std::collections::HashMap;

use roxmltree::{Document, Node, NodeId, ParsingOptions};

pub const NS_PROTOCOL: &str = "urn:oasis:names:tc:SAML:2.0:protocol";
pub const NS_ASSERTION: &str = "urn:oasis:names:tc:SAML:2.0:assertion";
pub const NS_METADATA: &str = "urn:oasis:names:tc:SAML:2.0:metadata";
pub const NS_DSIG: &str = "http://www.w3.org/2000/09/xmldsig#";
pub const NS_EXC_C14N: &str = "http://www.w3.org/2001/10/xml-exc-c14n#";

/// The largest document read (a SAML response, or IdP metadata).
pub const MAX_XML: usize = 1024 * 1024;
pub const MAX_NODES: u32 = 50_000;
pub const MAX_DEPTH: usize = 64;

/// `xml` parsed as a document, or why it cannot be read safely.
pub fn parse(xml: &str) -> Result<Document<'_>, String> {
    if xml.len() > MAX_XML {
        return Err("the XML is too large".into());
    }
    // Refused whatever their case or spacing: the parser would refuse a DTD
    // too, but nothing of one is ever handed to it.
    let upper = xml.to_ascii_uppercase();
    if upper.contains("<!DOCTYPE") || upper.contains("<!ENTITY") {
        return Err("the XML has a DTD or entity declarations, which are not allowed".into());
    }
    let options = ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_NODES,
    };
    let doc = Document::parse_with_options(xml, options)
        .map_err(|error| format!("the XML cannot be read ({error})"))?;
    if doc
        .descendants()
        .any(|node| node.ancestors().count() > MAX_DEPTH)
    {
        return Err("the XML is nested too deeply".into());
    }
    Ok(doc)
}

/// Whether `node` is the element `name` in namespace `ns`.
pub fn is(node: Node, ns: &str, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name && node.tag_name().namespace() == Some(ns)
}

/// `node`'s child elements named `name` in namespace `ns`.
pub fn children<'a, 'input>(
    node: Node<'a, 'input>,
    ns: &'a str,
    name: &'a str,
) -> impl Iterator<Item = Node<'a, 'input>> + 'a {
    node.children().filter(move |child| is(*child, ns, name))
}

/// `node`'s only child element named `name`; `Err` when there are several.
pub fn only_child<'a, 'input>(
    node: Node<'a, 'input>,
    ns: &'a str,
    name: &'a str,
) -> Result<Option<Node<'a, 'input>>, String> {
    let mut found = children(node, ns, name);
    let first = found.next();
    if found.next().is_some() {
        return Err(format!("more than one {name} where one is allowed"));
    }
    Ok(first)
}

/// All of `node`'s text (its text children joined; comments and processing
/// instructions are skipped, as canonicalization skips them for a signed
/// reference). `Err` when it has child elements: a value is plain text.
pub fn text_of(node: Node) -> Result<String, String> {
    let mut text = String::new();
    for child in node.children() {
        if child.is_element() {
            return Err(format!(
                "{} holds elements where text was expected",
                node.tag_name().name()
            ));
        }
        if child.is_text() {
            text.push_str(child.text().unwrap_or_default());
        }
    }
    Ok(text)
}

/// The names that make an attribute an element's ID (SAML's `ID`, XML
/// Signature's `Id`, and `id`), when they have no namespace.
const ID_NAMES: [&str; 3] = ["ID", "Id", "id"];

/// Every ID of a document and its element.
#[derive(Debug, Default)]
pub struct IdIndex {
    ids: HashMap<String, NodeId>,
}

impl IdIndex {
    /// The IDs of `doc`, or `Err` when an ID is given twice (on one element
    /// or two).
    pub fn of(doc: &Document) -> Result<Self, String> {
        let mut ids: HashMap<String, NodeId> = HashMap::new();
        for node in doc.descendants().filter(Node::is_element) {
            for attribute in node.attributes() {
                if attribute.namespace().is_some() || !ID_NAMES.contains(&attribute.name()) {
                    continue;
                }
                if ids
                    .insert(attribute.value().to_owned(), node.id())
                    .is_some()
                {
                    return Err(format!(
                        "the ID '{}' is used more than once",
                        attribute.value().chars().take(80).collect::<String>()
                    ));
                }
            }
        }
        Ok(Self { ids })
    }

    /// The element with the ID `id`.
    pub fn get(&self, id: &str) -> Option<NodeId> {
        self.ids.get(id).copied()
    }
}

/// An element's own `ID` attribute (SAML's).
pub fn id_of<'a>(node: Node<'a, '_>) -> Option<&'a str> {
    node.attribute("ID")
}

/// The name of an element or attribute as written (`ds:Signature`): its
/// prefix decides which namespace declarations canonical XML writes.
pub fn qname_of_element<'input>(doc: &Document<'input>, node: Node) -> &'input str {
    let text = doc.input_text();
    let start = node.range().start.saturating_add(1);
    let rest = text.get(start..).unwrap_or_default();
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
        .unwrap_or(rest.len());
    rest.get(..end).unwrap_or_default()
}

/// The prefix of a qualified name (`ds` of `ds:Signature`); empty for none.
pub fn prefix_of(qname: &str) -> &str {
    qname.split_once(':').map_or("", |(prefix, _)| prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dtds_and_entities_are_refused_before_parsing() {
        for xml in [
            "<!DOCTYPE x [<!ENTITY a \"b\">]><x>&a;</x>",
            "<?xml version=\"1.0\"?><!doctype x SYSTEM \"file:///etc/passwd\"><x/>",
            "<x><!ENTITY a \"b\"></x>",
            "<!DOCTYPE lolz [<!ENTITY lol \"lol\"><!ENTITY lol2 \"&lol;&lol;\">]><x>&lol2;</x>",
        ] {
            let error = parse(xml).unwrap_err();
            assert!(error.contains("DTD"), "{xml}: {error}");
        }
        // An undeclared entity is an error, never expanded.
        assert!(parse("<x>&xxe;</x>").is_err());
        assert!(parse("<x>&amp;&#65;</x>").is_ok());
    }

    #[test]
    fn size_and_depth_are_bounded() {
        let deep = format!(
            "{}{}",
            "<a>".repeat(MAX_DEPTH + 2),
            "</a>".repeat(MAX_DEPTH + 2)
        );
        assert!(parse(&deep).unwrap_err().contains("deeply"));
        let large = format!("<a>{}</a>", "x".repeat(MAX_XML));
        assert!(parse(&large).unwrap_err().contains("too large"));
    }

    #[test]
    fn duplicate_ids_anywhere_are_refused() {
        let doc = parse("<a ID=\"x\"><b Id=\"y\"/><c id=\"z\"/></a>").unwrap();
        let ids = IdIndex::of(&doc).unwrap();
        assert!(ids.get("x").is_some() && ids.get("y").is_some() && ids.get("z").is_some());
        for xml in [
            "<a ID=\"x\"><b ID=\"x\"/></a>",
            "<a ID=\"x\"><b Id=\"x\"/></a>",
            "<a ID=\"x\" id=\"x\"/>",
            "<a><b><c ID=\"x\"/></b><d ID=\"x\"/></a>",
        ] {
            let doc = parse(xml).unwrap();
            assert!(
                IdIndex::of(&doc).unwrap_err().contains("more than once"),
                "{xml}"
            );
        }
        // A namespaced attribute is not an ID.
        let doc = parse("<a xmlns:n=\"urn:n\" ID=\"x\" n:ID=\"x\"/>").unwrap();
        assert!(IdIndex::of(&doc).is_ok());
    }

    #[test]
    fn text_is_read_whole_and_elements_inside_are_refused() {
        let doc = parse("<a>ann@example.com<!-- cut -->.evil.example<?pi x?></a>").unwrap();
        assert_eq!(
            text_of(doc.root_element()).unwrap(),
            "ann@example.com.evil.example"
        );
        let doc = parse("<a>ann<b/>more</a>").unwrap();
        assert!(text_of(doc.root_element()).is_err());
        let doc = parse("<a><![CDATA[x<y]]>&amp;z</a>").unwrap();
        assert_eq!(text_of(doc.root_element()).unwrap(), "x<y&z");
    }

    #[test]
    fn names_are_read_as_written() {
        let doc = parse("<ds:Sig xmlns:ds=\"urn:d\"><plain/><ds:x\n/></ds:Sig>").unwrap();
        let root = doc.root_element();
        assert_eq!(qname_of_element(&doc, root), "ds:Sig");
        let names: Vec<&str> = root.children().map(|c| qname_of_element(&doc, c)).collect();
        assert_eq!(names, ["plain", "ds:x"]);
        assert_eq!(prefix_of("ds:x"), "ds");
        assert_eq!(prefix_of("x"), "");
    }
}
