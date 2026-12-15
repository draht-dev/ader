//! How scripts name tools. Follows draht/packages/codemode/src/names.ts.

/// The identifier a script uses for a name: characters that are not valid in a JavaScript
/// identifier become `_`. `my-tool` becomes `my_tool`, an empty name `_`.
pub(crate) fn to_identifier(name: &str) -> String {
    let mut identifier = String::with_capacity(name.len());
    for c in name.chars() {
        let valid = if identifier.is_empty() {
            c.is_ascii_alphabetic() || c == '_' || c == '$'
        } else {
            c.is_ascii_alphanumeric() || c == '_' || c == '$'
        };
        identifier.push(if valid { c } else { '_' });
    }
    if identifier.is_empty() {
        "_".into()
    } else {
        identifier
    }
}
