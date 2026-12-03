use std::ops::Range;

/// How a caller should present a formatter diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Formatting can proceed, but the input warrants inspection.
    Warning,
    /// A problem that prevents reliable formatting of the affected input.
    Error,
}

/// A message concerning a byte range in the input document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Indicates whether the problem is a warning or an error.
    pub severity: Severity,
    /// Human-readable description of the problem.
    pub message: String,
    /// Start-inclusive, end-exclusive UTF-8 byte offsets.
    pub span: Range<usize>,
}

/// The formatted document and any diagnostics emitted while producing it.
#[derive(Debug, Clone)]
#[must_use]
pub struct FormatOutput {
    /// Complete output, including any regions preserved verbatim.
    pub text: String,
    /// Problems reported while processing the input; empty when none were reported.
    pub diagnostics: Vec<Diagnostic>,
}
