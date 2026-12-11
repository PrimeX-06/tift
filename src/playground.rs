use crate::config::IndentStyle;
use crate::{CompiledConfig, Config, FileKind, Severity};
use std::cell::RefCell;
use wasm_bindgen::prelude::{JsError, wasm_bindgen};

thread_local! {
    static DEFAULTS: Config = Config::default();
    static CONFIG: RefCell<Option<CompiledConfig>> = const { RefCell::new(None) };
}

/// Return the formatter version used by the playground.
#[wasm_bindgen]
pub fn playground_version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

/// Formatted text and the first error, or the first diagnostic if no error occurred.
#[wasm_bindgen(getter_with_clone)]
pub struct PlaygroundOutput {
    pub text: String,
    pub diagnostic: Option<String>,
    pub has_error: bool,
}

/// Format a snippet with the playground's indentation settings.
///
/// # Errors
/// Returns a JavaScript error if the settings are invalid or formatting fails.
/// Diagnostics from a completed pass are returned in the output.
#[wasm_bindgen]
pub fn format_snippet(
    source: &str,
    bibtex: bool,
    indent_width: Option<usize>,
    use_tabs: bool,
) -> Result<PlaygroundOutput, JsError> {
    let kind = if bibtex {
        FileKind::Bibtex
    } else {
        FileKind::Tex
    };
    let (width, style) = DEFAULTS.with(|defaults| {
        let width = indent_width.unwrap_or(defaults.indent.width);
        let style = if use_tabs {
            IndentStyle::Tabs
        } else if indent_width.is_some() {
            IndentStyle::Spaces
        } else {
            defaults.indent.style
        };
        (width, style)
    });
    let output = CONFIG.with_borrow_mut(|cached| {
        let config = match cached {
            Some(config)
                if config.config.indent.width == width && config.config.indent.style == style =>
            {
                config
            }
            _ => {
                let mut settings = DEFAULTS.with(Clone::clone);
                settings.indent.width = width;
                settings.indent.style = style;
                cached.insert(
                    crate::compile_config(settings)
                        .map_err(|error| JsError::new(&error.to_string()))?,
                )
            }
        };
        crate::format_input(
            crate::DocumentInput::Borrowed(source),
            kind,
            config,
            crate::TraceLevel::Off,
        )
        .map(|report| report.output)
        .map_err(|error| JsError::new(&error.to_string()))
    })?;
    let error = output
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.severity == Severity::Error);
    let diagnostic = error
        .or_else(|| output.diagnostics.first())
        .map(|diagnostic| diagnostic.message.clone());
    Ok(PlaygroundOutput {
        text: output.text,
        diagnostic,
        has_error: error.is_some(),
    })
}
