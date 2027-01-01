use std::ops::Range;

/// Indicates how a diagnostic affects formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Formatting can proceed, but the input warrants inspection.
    Warning,
    /// A problem that prevents reliable formatting of the affected input.
    Error,
}

/// A formatting issue associated with a span of the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Impact of the issue on formatting.
    pub severity: Severity,
    /// Human-readable description of the issue.
    pub message: String,
    /// Start-inclusive, end-exclusive UTF-8 byte offsets.
    pub span: Range<usize>,
}

/// Formatted text and diagnostics from a formatting run.
#[derive(Debug, Clone)]
#[must_use]
pub struct FormatOutput {
    /// Complete output, including any regions preserved verbatim.
    pub text: String,
    /// Issues encountered while processing the input.
    pub diagnostics: Vec<Diagnostic>,
}
