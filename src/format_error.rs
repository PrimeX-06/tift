use std::ops::Range;

/// A failure that prevents the formatter from returning a complete document.
#[derive(Debug, thiserror::Error)]
pub enum FormatError {
    /// An internal formatter operation panicked on an unwinding target.
    #[error("internal formatter error: {0}")]
    Internal(String),
    /// The input could not be parsed using the configured syntax.
    #[error("{0}")]
    Syntax(String),
    /// A closing construct disagrees with its opening construct.
    #[error("{closing} at byte {at}; {opening} at byte {opener}", at = .closer.start)]
    StructuralMismatch {
        /// Description of the construct that opened the region.
        opening: String,
        /// Description of the unexpected closing construct.
        closing: String,
        /// Byte offset of the opening construct in the input.
        opener: usize,
        /// End-exclusive byte range of the closing construct in the input.
        closer: Range<usize>,
    },
    /// A replacement rule failed during evaluation.
    #[error("replacement failed: {0}")]
    Replacement(String),
}

const BYTE_OFFSET_PREFIX: &str = " at byte ";

fn leading_offset(text: &str) -> Option<(usize, &str)> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let (number, suffix) = text.split_at(digits);
    Some((number.parse().ok()?, suffix))
}

impl FormatError {
    pub(crate) fn byte_offset(&self) -> Option<usize> {
        match self {
            Self::StructuralMismatch { closer, .. } => Some(closer.start),
            Self::Syntax(message) => {
                let (_, location) = message.split_once(BYTE_OFFSET_PREFIX)?;
                leading_offset(location).map(|(offset, _)| offset)
            }
            Self::Replacement(_) | Self::Internal(_) => None,
        }
    }

    /// Maps both the failure and its opener, keeping unmappable offsets unchanged.
    pub(crate) fn map_byte_offsets(self, offset: impl Fn(usize) -> Option<usize>) -> Self {
        use std::fmt::Write;

        match self {
            Self::StructuralMismatch {
                opening,
                closing,
                opener,
                closer,
            } => {
                let mapped = |at| offset(at).unwrap_or(at);
                Self::StructuralMismatch {
                    opening,
                    closing,
                    opener: mapped(opener),
                    closer: mapped(closer.start)..mapped(closer.end),
                }
            }
            Self::Syntax(message) => {
                let Some((prefix, locations)) = message.split_once(BYTE_OFFSET_PREFIX) else {
                    return Self::Syntax(message);
                };
                let mut mapped = String::with_capacity(message.len());
                mapped.push_str(prefix);
                for location in locations.split(BYTE_OFFSET_PREFIX) {
                    mapped.push_str(BYTE_OFFSET_PREFIX);
                    if let Some((at, suffix)) = leading_offset(location)
                        && let Some(original) = offset(at)
                    {
                        write!(mapped, "{original}{suffix}")
                            .expect("writing to a String cannot fail");
                    } else {
                        mapped.push_str(location);
                    }
                }
                Self::Syntax(mapped)
            }
            error @ (Self::Replacement(_) | Self::Internal(_)) => error,
        }
    }
}

#[cfg_attr(
    all(target_arch = "wasm32", target_os = "unknown"),
    expect(
        clippy::unnecessary_wraps,
        reason = "Native targets map panics to FormatError; no-unwind targets retain the shared fallible API."
    )
)]
pub fn recover<T>(run: impl FnOnce() -> T) -> Result<T, FormatError> {
    #[cfg(panic = "unwind")]
    {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).map_err(|payload| {
            let detail = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("unknown cause");
            FormatError::Internal(detail.to_owned())
        })
    }
    #[cfg(not(panic = "unwind"))]
    Ok(run())
}
