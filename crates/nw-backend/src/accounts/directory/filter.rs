//! LDAP search filters built from what a person typed, and group names.
//!
//! Every value put into a filter goes through [`escape`] (RFC 4515): a
//! name like `*)(objectClass=*` must match nothing, not every entry
//! (LDAP injection). Filters are then checked by `ldap3`'s RFC 4515 parser
//! before they are sent.

/// `value` as an RFC 4515 assertion value: `*`, `(`, `)`, `\` and NUL as
/// `\2a`, `\28`, `\29`, `\5c` and `\00`, and also every byte outside
/// printable ASCII (so no control character or odd encoding reaches the
/// server unescaped).
pub fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'*' | b'(' | b')' | b'\\' | 0 => out.push_str(&format!("\\{byte:02x}")),
            0x20..=0x7e => out.push(char::from(byte)),
            _ => out.push_str(&format!("\\{byte:02x}")),
        }
    }
    out
}

/// Whether `name` can be an attribute description in a filter: a name
/// (`sAMAccountName`) or an OID (`2.5.4.3`), without options.
pub fn valid_attribute(name: &str) -> bool {
    let name_like = name.len() <= 64
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let oid_like = name.len() <= 64
        && !name.is_empty()
        && name
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    name_like || oid_like
}

/// Why `filter` (the admin's filter for user entries) cannot be used, or
/// `Ok`. Empty is allowed (any entry).
pub fn check_user_filter(filter: &str) -> Result<(), String> {
    if filter.is_empty() {
        return Ok(());
    }
    if filter.len() > 1024 || filter.chars().any(char::is_control) {
        return Err("the user filter is too long or has control characters".into());
    }
    if !filter.starts_with('(') || !filter.ends_with(')') {
        return Err("the user filter must be in parentheses, like (objectClass=user)".into());
    }
    if ldap3::parse_filter(filter).is_err() {
        return Err("the user filter is not a valid LDAP filter".into());
    }
    Ok(())
}

/// The filter finding the user who typed `typed`: one of `attributes`
/// equals it, within the admin's `user_filter`.
pub fn user_search(user_filter: &str, attributes: &[String], typed: &str) -> String {
    let value = escape(typed);
    let names: Vec<String> = attributes
        .iter()
        .filter(|a| valid_attribute(a))
        .map(|a| format!("({a}={value})"))
        .collect();
    let any_name = match names.as_slice() {
        [one] => one.clone(),
        many => format!("(|{})", many.concat()),
    };
    if user_filter.is_empty() {
        any_name
    } else {
        format!("(&{user_filter}{any_name})")
    }
}

/// Active Directory's "in chain" rule: groups `user_dn` is a member of,
/// directly or through other groups.
pub const IN_CHAIN: &str = "1.2.840.113556.1.4.1941";

pub fn nested_groups(user_dn: &str) -> String {
    format!("(member:{IN_CHAIN}:={})", escape(user_dn))
}

/// The DN's relative names, split at unescaped commas, each trimmed.
fn rdns(dn: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for c in dn.chars() {
        if escaped {
            current.push(c);
            escaped = false;
        } else if c == '\\' {
            current.push(c);
            escaped = true;
        } else if c == ',' || c == ';' {
            parts.push(current.trim().to_owned());
            current.clear();
        } else {
            current.push(c);
        }
    }
    parts.push(current.trim().to_owned());
    parts
}

/// A DN compared without case or spaces around `,` and `=`.
pub fn normalize_dn(dn: &str) -> String {
    rdns(dn)
        .iter()
        .map(|rdn| match rdn.split_once('=') {
            Some((kind, value)) => format!("{}={}", kind.trim(), value.trim()),
            None => rdn.clone(),
        })
        .collect::<Vec<_>>()
        .join(",")
        .to_lowercase()
}

/// The value of a DN's first relative name, unescaped: `Camera Admins` of
/// `CN=Camera Admins,OU=Groups,DC=example,DC=com`.
pub fn first_value(dn: &str) -> String {
    let first = rdns(dn).into_iter().next().unwrap_or_default();
    let value = first
        .split_once('=')
        .map_or(first.as_str(), |(_, v)| v)
        .trim();
    let mut out = String::new();
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        // `\,` or a two-digit hex byte (`\2C`).
        let hex: String = chars.clone().take(2).collect();
        if hex.len() == 2 && hex.chars().all(|h| h.is_ascii_hexdigit()) {
            if let Ok(byte) = u8::from_str_radix(&hex, 16) {
                if byte.is_ascii() {
                    out.push(char::from(byte));
                    chars.next();
                    chars.next();
                    continue;
                }
            }
        }
        if let Some(next) = chars.next() {
            out.push(next);
        }
    }
    out
}

/// Whether a mapping's `group` names the group `group_dn`: a DN (it has an
/// `=`) is compared as a DN; a plain name with the group's own name (its
/// first relative name, usually the CN). Case does not matter.
pub fn group_matches(group: &str, group_dn: &str) -> bool {
    let group = group.trim();
    if group.is_empty() {
        return false;
    }
    if group.contains('=') {
        normalize_dn(group) == normalize_dn(group_dn)
    } else {
        first_value(group_dn).to_lowercase() == group.to_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4515_metacharacters_are_escaped() {
        assert_eq!(escape("ann"), "ann");
        assert_eq!(escape("a*b"), "a\\2ab");
        assert_eq!(escape("(x)"), "\\28x\\29");
        assert_eq!(escape("back\\slash"), "back\\5cslash");
        assert_eq!(escape("nul\0"), "nul\\00");
        assert_eq!(escape("é"), "\\c3\\a9", "UTF-8 bytes, each escaped");
        assert_eq!(escape("ann@example.com"), "ann@example.com");
    }

    #[test]
    fn an_injected_name_stays_one_value() {
        let attributes = vec!["sAMAccountName".to_owned(), "userPrincipalName".to_owned()];
        for typed in [
            "*",
            "*)(objectClass=*",
            "ann)(|(cn=*",
            "admin)(&",
            "\\2a",
            "x\0y",
        ] {
            let filter = user_search("(objectClass=user)", &attributes, typed);
            // Still one well-formed filter, and the typed text is not a wildcard.
            let parsed = ldap3::parse_filter(&filter);
            assert!(parsed.is_ok(), "{filter}");
            assert!(!filter.contains("=*)"), "{filter}");
            assert_eq!(
                filter.matches('(').count(),
                filter.matches(')').count(),
                "{filter}"
            );
            assert_eq!(
                filter,
                format!(
                    "(&(objectClass=user)(|(sAMAccountName={v})(userPrincipalName={v})))",
                    v = escape(typed)
                )
            );
        }
        assert_eq!(
            user_search("", &["uid".to_owned()], "ann"),
            "(uid=ann)",
            "no user filter: the name alone"
        );
        assert_eq!(
            nested_groups("CN=Ann (Ops),OU=Staff,DC=example,DC=com"),
            "(member:1.2.840.113556.1.4.1941:=CN=Ann \\28Ops\\29,OU=Staff,DC=example,DC=com)"
        );
        assert!(ldap3::parse_filter(nested_groups("CN=*,DC=x")).is_ok());
    }

    #[test]
    fn user_filters_and_attribute_names_are_checked() {
        assert!(check_user_filter("").is_ok());
        assert!(check_user_filter("(&(objectCategory=person)(objectClass=user))").is_ok());
        assert!(check_user_filter("objectClass=user").is_err());
        assert!(check_user_filter("(&(objectClass=user)").is_err());
        assert!(check_user_filter("(objectClass=user)\n").is_err());
        assert!(valid_attribute("sAMAccountName") && valid_attribute("2.5.4.3"));
        for bad in ["", "1abc", "cn=x", "member;range=0-10", "a b", "2..5"] {
            assert!(!valid_attribute(bad), "{bad}");
        }
    }

    #[test]
    fn groups_match_by_dn_or_by_name() {
        let dn = "CN=Camera Admins,OU=Groups,DC=example,DC=com";
        assert!(group_matches("camera admins", dn));
        assert!(group_matches(
            "cn=camera admins, ou=groups, dc=example, dc=com",
            dn
        ));
        assert!(!group_matches("Camera", dn));
        assert!(!group_matches(
            "CN=Camera Admins,OU=Other,DC=example,DC=com",
            dn
        ));
        assert!(!group_matches("", dn));
        assert!(group_matches("Ops, East", "CN=Ops\\, East,OU=Groups,DC=x"));
        assert!(group_matches("Ops, East", "CN=Ops\\2C East,OU=Groups,DC=x"));
        assert_eq!(normalize_dn("CN=A\\,B , DC=x"), "cn=a\\,b,dc=x");
    }
}
