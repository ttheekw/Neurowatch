//! Exclusive XML Canonicalization 1.0 (`http://www.w3.org/2001/10/xml-exc-c14n#`,
//! and `#WithComments`) of an element and what it holds, as XML Signature
//! needs it: the bytes a digest or signature is computed over.
//!
//! Written for the subtree of one element, with one element (the enveloped
//! signature) left out. Namespace declarations are written where a name in
//! the output first uses them ("visibly utilized"), unless the nearest
//! element written above already declared the same; prefixes listed in an
//! `InclusiveNamespaces PrefixList` are written as inclusive canonicalization
//! would. Attributes are sorted by namespace URI then local name, characters
//! are escaped as the specification says, and comments are kept only with
//! comments asked for.

use std::collections::BTreeMap;

use roxmltree::{Document, Node, NodeId};

use super::xml::{prefix_of, qname_of_element};

/// How to canonicalize.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// `#WithComments`.
    pub with_comments: bool,
    /// The `InclusiveNamespaces PrefixList` (`#default` for the default
    /// namespace).
    pub inclusive_prefixes: Vec<String>,
    /// An element left out with everything in it (the enveloped signature).
    pub exclude: Option<NodeId>,
}

/// The prefix list of an `InclusiveNamespaces` element's `PrefixList`.
pub fn prefix_list(value: &str) -> Vec<String> {
    value
        .split_whitespace()
        .map(|prefix| {
            if prefix == "#default" {
                String::new()
            } else {
                prefix.to_owned()
            }
        })
        .collect()
}

fn escape_text(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#xD;"),
            c => out.push(c),
        }
    }
}

fn escape_attribute(value: &str, out: &mut String) {
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&#x9;"),
            '\n' => out.push_str("&#xA;"),
            '\r' => out.push_str("&#xD;"),
            c => out.push(c),
        }
    }
}

/// Namespace prefixes (empty: the default namespace) declared by the
/// elements written so far, nearest last.
type Rendered = BTreeMap<String, String>;

/// The canonical form of `node` (an element) and everything in it.
pub fn canonicalize(doc: &Document, node: Node, options: &Options) -> Result<String, String> {
    if !node.is_element() {
        return Err("only an element can be canonicalized".into());
    }
    let mut out = String::new();
    write_node(doc, node, options, &Rendered::new(), &mut out)?;
    Ok(out)
}

fn write_node(
    doc: &Document,
    node: Node,
    options: &Options,
    rendered: &Rendered,
    out: &mut String,
) -> Result<(), String> {
    if options.exclude == Some(node.id()) {
        return Ok(());
    }
    match node.node_type() {
        roxmltree::NodeType::Element => write_element(doc, node, options, rendered, out),
        roxmltree::NodeType::Text => {
            escape_text(node.text().unwrap_or_default(), out);
            Ok(())
        }
        roxmltree::NodeType::Comment => {
            if options.with_comments {
                out.push_str("<!--");
                out.push_str(node.text().unwrap_or_default());
                out.push_str("-->");
            }
            Ok(())
        }
        roxmltree::NodeType::PI => {
            if let Some(pi) = node.pi() {
                out.push_str("<?");
                out.push_str(pi.target);
                if let Some(value) = pi.value.filter(|v| !v.is_empty()) {
                    out.push(' ');
                    out.push_str(value);
                }
                out.push_str("?>");
            }
            Ok(())
        }
        roxmltree::NodeType::Root => Ok(()),
    }
}

fn write_element(
    doc: &Document,
    node: Node,
    options: &Options,
    rendered: &Rendered,
    out: &mut String,
) -> Result<(), String> {
    // Namespaces in scope here (the `xml` prefix is never declared).
    let mut in_scope: BTreeMap<String, String> = BTreeMap::new();
    for ns in node.namespaces() {
        let prefix = ns.name().unwrap_or_default();
        if prefix == "xml" {
            continue;
        }
        in_scope.insert(prefix.to_owned(), ns.uri().to_owned());
    }
    let qname = qname_of_element(doc, node);
    if qname.is_empty() {
        return Err("an element without a name".into());
    }
    // Prefixes this element and its attributes use, and the listed ones.
    let mut wanted: Vec<String> = vec![prefix_of(qname).to_owned()];
    let mut attributes: Vec<(String, String, String, String)> = Vec::new();
    for attribute in node.attributes() {
        let range = attribute.range_qname();
        let attr_qname = doc.input_text().get(range).unwrap_or(attribute.name());
        let prefix = prefix_of(attr_qname);
        if !prefix.is_empty() && prefix != "xml" {
            wanted.push(prefix.to_owned());
        }
        attributes.push((
            attribute.namespace().unwrap_or_default().to_owned(),
            attribute.name().to_owned(),
            attr_qname.to_owned(),
            attribute.value().to_owned(),
        ));
    }
    for prefix in &options.inclusive_prefixes {
        // Listed prefixes are written when in scope (the default namespace
        // also when it was undeclared, as inclusive canonicalization does).
        if in_scope.contains_key(prefix) || prefix.is_empty() {
            wanted.push(prefix.clone());
        }
    }
    wanted.sort();
    wanted.dedup();

    let mut declared: Vec<(String, String)> = Vec::new();
    let mut next = rendered.clone();
    for prefix in wanted {
        let uri = in_scope.get(&prefix).cloned().unwrap_or_default();
        if prefix.is_empty() {
            if uri.is_empty() {
                // `xmlns=""` only to undo a default declared above.
                if rendered.get("").is_some_and(|above| !above.is_empty()) {
                    declared.push((String::new(), String::new()));
                    next.insert(String::new(), String::new());
                }
                continue;
            }
        } else if uri.is_empty() {
            return Err(format!("the prefix '{prefix}' is not declared"));
        }
        if rendered.get(&prefix) != Some(&uri) {
            declared.push((prefix.clone(), uri.clone()));
            next.insert(prefix, uri);
        }
    }
    attributes.sort_by(|a, b| (a.0.as_str(), a.1.as_str()).cmp(&(b.0.as_str(), b.1.as_str())));

    out.push('<');
    out.push_str(qname);
    for (prefix, uri) in &declared {
        if prefix.is_empty() {
            out.push_str(" xmlns=\"");
        } else {
            out.push_str(" xmlns:");
            out.push_str(prefix);
            out.push_str("=\"");
        }
        escape_attribute(uri, out);
        out.push('"');
    }
    for (_, _, attr_qname, value) in &attributes {
        out.push(' ');
        out.push_str(attr_qname);
        out.push_str("=\"");
        escape_attribute(value, out);
        out.push('"');
    }
    out.push('>');
    for child in node.children() {
        write_node(doc, child, options, &next, out)?;
    }
    out.push_str("</");
    out.push_str(qname);
    out.push('>');
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::saml::xml::parse;

    fn c14n(xml: &str, options: &Options) -> String {
        let doc = parse(xml).unwrap();
        canonicalize(&doc, doc.root_element(), options).unwrap()
    }

    fn c14n_of(xml: &str, name: &str, options: &Options) -> String {
        let doc = parse(xml).unwrap();
        let node = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == name)
            .unwrap();
        canonicalize(&doc, node, options).unwrap()
    }

    // Expected outputs below were produced by libxml2's exclusive
    // canonicalization (lxml `tostring(method="c14n", exclusive=True)`),
    // an implementation independent of this one.

    #[test]
    fn empty_elements_attributes_and_escapes_follow_the_specification() {
        // A literal tab in an attribute is a space once parsed; `&#9;` stays a tab.
        let xml = "<doc b='2' a=\"1&amp;&lt;&quot;\t&#9;&#13;&#10;\" ><e/><t>a &amp; b &lt; c &gt; d&#13;</t></doc>";
        assert_eq!(
            c14n(xml, &Options::default()),
            "<doc a=\"1&amp;&lt;&quot; &#x9;&#xD;&#xA;\" b=\"2\"><e></e><t>a &amp; b &lt; c &gt; d&#xD;</t></doc>"
        );
    }

    #[test]
    fn only_visibly_used_namespaces_are_declared_where_first_used() {
        let xml = "<a:root xmlns:a=\"urn:a\" xmlns:b=\"urn:b\" xmlns:unused=\"urn:u\" xmlns=\"urn:default\">\
<b:child a:attr=\"1\" plain=\"2\"><inner/></b:child></a:root>";
        assert_eq!(
            c14n(xml, &Options::default()),
            "<a:root xmlns:a=\"urn:a\"><b:child xmlns:b=\"urn:b\" plain=\"2\" a:attr=\"1\"><inner xmlns=\"urn:default\"></inner></b:child></a:root>"
        );
        // A subtree declares what its ancestors declared, once.
        assert_eq!(
            c14n_of(xml, "child", &Options::default()),
            "<b:child xmlns:a=\"urn:a\" xmlns:b=\"urn:b\" plain=\"2\" a:attr=\"1\"><inner xmlns=\"urn:default\"></inner></b:child>"
        );
    }

    #[test]
    fn attributes_sort_by_namespace_uri_then_local_name() {
        let xml = "<e xmlns:z=\"urn:a\" xmlns:y=\"urn:b\" y:b=\"1\" z:c=\"2\" d=\"3\" a=\"4\"/>";
        assert_eq!(
            c14n(xml, &Options::default()),
            "<e xmlns:y=\"urn:b\" xmlns:z=\"urn:a\" a=\"4\" d=\"3\" z:c=\"2\" y:b=\"1\"></e>"
        );
    }

    #[test]
    fn a_default_namespace_is_undone_only_when_one_was_written() {
        let xml = "<r xmlns=\"urn:x\"><c xmlns=\"\"><d/></c></r>";
        assert_eq!(
            c14n(xml, &Options::default()),
            "<r xmlns=\"urn:x\"><c xmlns=\"\"><d></d></c></r>"
        );
        // Subtree of the undeclared element: nothing to undo.
        assert_eq!(c14n_of(xml, "c", &Options::default()), "<c><d></d></c>");
    }

    #[test]
    fn redeclared_prefixes_are_written_again() {
        let xml = "<p:a xmlns:p=\"urn:1\"><p:b xmlns:p=\"urn:2\"><p:c/></p:b><p:d/></p:a>";
        assert_eq!(
            c14n(xml, &Options::default()),
            "<p:a xmlns:p=\"urn:1\"><p:b xmlns:p=\"urn:2\"><p:c></p:c></p:b><p:d></p:d></p:a>"
        );
    }

    #[test]
    fn inclusive_prefixes_are_written_when_in_scope() {
        let xml = "<a:r xmlns:a=\"urn:a\" xmlns:xs=\"http://www.w3.org/2001/XMLSchema\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\
<a:v xsi:type=\"xs:string\">x</a:v></a:r>";
        assert_eq!(
            c14n_of(xml, "v", &Options::default()),
            "<a:v xmlns:a=\"urn:a\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"xs:string\">x</a:v>"
        );
        let options = Options {
            inclusive_prefixes: prefix_list("xs #default"),
            ..Options::default()
        };
        assert_eq!(
            c14n_of(xml, "v", &options),
            "<a:v xmlns:a=\"urn:a\" xmlns:xs=\"http://www.w3.org/2001/XMLSchema\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"xs:string\">x</a:v>"
        );
    }

    #[test]
    fn comments_are_kept_only_when_asked_and_excluded_elements_vanish() {
        let xml = "<a><!-- note --><b>x<!--y-->z</b><?pi data?><sig><c/></sig></a>";
        assert_eq!(
            c14n(xml, &Options::default()),
            "<a><b>xz</b><?pi data?><sig><c></c></sig></a>"
        );
        assert_eq!(
            c14n(
                xml,
                &Options {
                    with_comments: true,
                    ..Options::default()
                }
            ),
            "<a><!-- note --><b>x<!--y-->z</b><?pi data?><sig><c></c></sig></a>"
        );
        let doc = parse(xml).unwrap();
        let sig = doc
            .descendants()
            .find(|n| n.tag_name().name() == "sig")
            .unwrap();
        let options = Options {
            exclude: Some(sig.id()),
            ..Options::default()
        };
        assert_eq!(
            canonicalize(&doc, doc.root_element(), &options).unwrap(),
            "<a><b>xz</b><?pi data?></a>"
        );
    }

    #[test]
    fn whitespace_and_line_ends_are_kept_and_normalized() {
        let xml = "<a>\r\n  <b attr=\"x\r\ny\"> t </b>\r\n</a>";
        assert_eq!(
            c14n(xml, &Options::default()),
            "<a>\n  <b attr=\"x y\"> t </b>\n</a>"
        );
    }
}
