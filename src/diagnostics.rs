//! Compiler-style diagnostics produced by the structured type engine.

use crate::types::TypeId;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConversionContext {
    #[default]
    Other,
    Initializer,
    Assignment,
    Return,
}

#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub start: usize,
    pub end: usize,
    /// 1 = error, 2 = warning.
    pub severity: u8,
    pub code: &'static str,
    pub message: String,
    /// Conversion source and target for incompatible-type diagnostics.
    pub from_type: Option<TypeId>,
    pub to_type: Option<TypeId>,
    /// Whether a JLS 5.5 cast from the source type to the target type is legal.
    pub castable: bool,
    /// Whether the source is an `Optional<T>` whose element can be unwrapped
    /// to the expected target type.
    pub unwrap_optional: bool,
    pub conversion_context: ConversionContext,
}

/// Maps legacy/string-based diagnostic messages onto the single javac-like
/// wording and stable code used by the structured type engine. Diagnostics
/// that have no structured equivalent pass through unchanged (except for the
/// stable codes supplied by the caller).
pub(crate) fn canonical_legacy(
    message: &str,
    code: Option<&'static str>,
) -> (String, Option<&'static str>) {
    if let Some(name) = between(message, "cannot find method '", "' in '") {
        return (
            format!("cannot find symbol: method {name}"),
            Some("unresolved-method"),
        );
    }
    if let Some(name) = between(message, "cannot find field '", "' in '") {
        return (
            format!("cannot find symbol: variable {name}"),
            Some("unresolved-field"),
        );
    }
    if let Some(name) = quoted_after(message, "cannot resolve name '") {
        return (
            format!("cannot find symbol: variable {name}"),
            Some("unresolved-name"),
        );
    }
    if let Some(name) = quoted_after(message, "cannot resolve type '") {
        return (
            format!("cannot find symbol: class {name}"),
            Some("unresolved-type"),
        );
    }
    if let Some(name) = quoted_after(message, "unhandled exception type '") {
        return (
            format!("unreported exception {name}; must be caught or declared to be thrown"),
            Some("checked-exception"),
        );
    }
    if let Some(name) = quoted_after(message, "overridden method does not throw '") {
        return (
            format!("overridden method does not throw {name}"),
            Some("override-throws"),
        );
    }
    if message == "cannot return a value from void method" {
        return (
            "incompatible types: unexpected return value".to_owned(),
            Some("unexpected-return-value"),
        );
    }
    if message == "missing return statement" {
        return (message.to_owned(), Some("missing-return"));
    }
    if message == "missing return value" {
        return (message.to_owned(), Some("missing-return-value"));
    }
    if message == "unreachable statement" {
        return (message.to_owned(), Some("unreachable"));
    }
    if message.starts_with("incompatible types: ") {
        return (message.to_owned(), Some("incompatible-types"));
    }
    if let Some(name) = quoted_after(message, "no suitable method '") {
        return (
            format!("no suitable method found for {name}"),
            Some("no-suitable-method"),
        );
    }
    if let Some(name) = quoted_after(message, "no suitable constructor for '") {
        return (
            format!("no suitable constructor found for {name}"),
            Some("unresolved-constructor"),
        );
    }
    if message.starts_with("cannot resolve import '") && code.is_none() {
        return (message.to_owned(), Some("unresolved-import"));
    }
    (message.to_owned(), code)
}

fn between(message: &str, prefix: &str, separator: &str) -> Option<String> {
    let rest = message.strip_prefix(prefix)?;
    let end = rest.find(separator)?;
    Some(rest[..end].to_owned())
}

fn quoted_after(message: &str, prefix: &str) -> Option<String> {
    let rest = message.strip_prefix(prefix)?;
    let end = rest.find('\'')?;
    Some(rest[..end].to_owned())
}

#[cfg(test)]
mod tests {
    use super::canonical_legacy;

    #[test]
    fn legacy_messages_become_structured_texts_and_codes() {
        assert_eq!(
            canonical_legacy("cannot find method 'missing' in 'Service'", None),
            (
                "cannot find symbol: method missing".to_owned(),
                Some("unresolved-method")
            )
        );
        assert_eq!(
            canonical_legacy("cannot find field 'count' in 'Service'", None),
            (
                "cannot find symbol: variable count".to_owned(),
                Some("unresolved-field")
            )
        );
        assert_eq!(
            canonical_legacy("cannot resolve name 'value'", None),
            (
                "cannot find symbol: variable value".to_owned(),
                Some("unresolved-name")
            )
        );
        assert_eq!(
            canonical_legacy(
                "unhandled exception type 'LocalChecked'",
                Some("checked-exception")
            ),
            (
                "unreported exception LocalChecked; must be caught or declared to be thrown"
                    .to_owned(),
                Some("checked-exception")
            )
        );
        assert_eq!(
            canonical_legacy(
                "overridden method does not throw 'Exception'",
                Some("override-throws")
            ),
            (
                "overridden method does not throw Exception".to_owned(),
                Some("override-throws")
            )
        );
        assert_eq!(
            canonical_legacy("no suitable method 'add' for 2 argument(s)", None),
            (
                "no suitable method found for add".to_owned(),
                Some("no-suitable-method")
            )
        );
    }
}
