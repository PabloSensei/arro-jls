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
