use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Formatting can proceed, but the input warrants inspection.
    Warning,
    /// A problem that prevents reliable formatting of the affected input.
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    pub message: String,
    /// Start-inclusive, end-exclusive UTF-8 byte offsets.
    pub span: Range<usize>,
}

#[derive(Debug, Clone)]
#[must_use]
pub struct FormatOutput {
    /// Complete output, including any regions preserved verbatim.
    pub text: String,
    pub diagnostics: Vec<Diagnostic>,
}
