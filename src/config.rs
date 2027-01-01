//! Formatter settings, file classification, and validation of reusable configuration.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Compiles the configuration for reuse across documents.
///
/// # Errors
/// Returns a configuration error if a setting or formatting rule is invalid.
pub fn compile_config(config: Config) -> Result<CompiledConfig, ConfigError> {
    CompiledConfig::try_new(config)
}

/// The source format selected for an input file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// A TeX document or documentation driver.
    Tex,
    /// A stand-alone `TikZ` or PGF drawing.
    Tikz,
    /// A package, definition, or package configuration file.
    Style,
    /// A document class or class-option file.
    Class,
    /// Bibliography entries in a `.bib` database.
    Bibtex,
    /// A `.bst` bibliography style program.
    Bst,
    /// A `.ist` index style specification.
    Ist,
    /// Documented package or font source with interleaved code and prose.
    Dtx,
    /// An installation script that extracts documented sources.
    Ins,
}

impl FileKind {
    /// Classify a supported extension without case sensitivity.
    #[must_use]
    pub fn from_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?;
        if ["tex", "ltx", "drv"]
            .iter()
            .any(|suffix| extension.eq_ignore_ascii_case(suffix))
        {
            Some(Self::Tex)
        } else if extension.eq_ignore_ascii_case("tikz") || extension.eq_ignore_ascii_case("pgf") {
            Some(Self::Tikz)
        } else if ["sty", "def", "cfg", "fd", "bbx", "cbx", "lbx", "dbx"]
            .iter()
            .any(|suffix| extension.eq_ignore_ascii_case(suffix))
        {
            Some(Self::Style)
        } else if ["cls", "clo", "lco"]
            .iter()
            .any(|suffix| extension.eq_ignore_ascii_case(suffix))
        {
            Some(Self::Class)
        } else if extension.eq_ignore_ascii_case("bib") {
            Some(Self::Bibtex)
        } else if extension.eq_ignore_ascii_case("bst") {
            Some(Self::Bst)
        } else if extension.eq_ignore_ascii_case("ist") {
            Some(Self::Ist)
        } else if ["dtx", "fdd"]
            .iter()
            .any(|suffix| extension.eq_ignore_ascii_case(suffix))
        {
            Some(Self::Dtx)
        } else if extension.eq_ignore_ascii_case("ins") {
            Some(Self::Ins)
        } else {
            None
        }
    }
}

/// Editable formatter settings. Omitted TOML fields use their built-in defaults.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    /// Shared width settings for source layout.
    pub layout: LayoutConfig,
    /// List label layout and overrides.
    pub lists: ListConfig,
    /// Formatting rules for `Beamer` constructs.
    pub beamer: BeamerConfig,
    /// Graphics and plot formatting rules for `TikZ` and `pgfplots`.
    pub tikz: TikzConfig,
    /// Indentation and declaration grouping before the document body.
    pub preamble: PreambleConfig,

    /// A sibling documentation driver typesets this DTX file.
    #[serde(skip)]
    pub docinput_listing: bool,
    /// Root documents and decoding rules for a multi-file project.
    #[serde(skip_serializing_if = "ProjectConfig::is_empty")]
    pub project: ProjectConfig,
    /// Persistent cache used by the native formatter.
    pub cache: CacheConfig,
    /// Indentation units and overrides for nested constructs.
    pub indent: IndentConfig,
    /// Column alignment and table layout rules.
    pub alignment: crate::alignment::AlignmentConfig,
    /// Formatting of files embedded in literal `filecontents` environments.
    pub embedded: EmbeddedConfig,
    /// Layout and cleanup of bibliography entries.
    pub bibtex: crate::bibtex::BibtexConfig,
    /// Specialized layout for embedded programming constructs.
    pub code: crate::code_layout::CodeConfig,
    /// Spacing and line breaks inside mathematics.
    pub math: crate::math_layout::MathConfig,
    /// Layout of supported bracket and directory trees.
    pub trees: crate::tree_layout::TreeConfig,
    /// Layout of argument lists and their contents.
    pub arguments: crate::argument_layout::ArgumentLayoutConfig,
    /// Paragraph wrapping and heading layout.
    pub wrap: crate::wrap::WrapConfig,
    /// Recognition and placement of prose sentence boundaries.
    pub sentences: crate::wrap::SentenceConfig,
    /// Trailing whitespace and consecutive blank lines.
    pub whitespace: WhitespaceConfig,
    /// Wrapping and alignment of comments.
    pub comments: CommentConfig,
    /// Line-ending style and final newline policy.
    pub output: OutputConfig,
    /// Structural locations where lines can be split or joined.
    pub breaks: BreakConfig,
    /// Built-in syntax extensions, declarations, and parser overrides.
    pub syntax: SyntaxConfig,
    /// Constructs to preserve across formatting stages.
    pub protect: ProtectConfig,
    /// Ordered substitutions applied before or after layout.
    pub replacements: Vec<crate::replacements::ReplacementConfig>,
    /// File selection and parallelism for batch processing.
    pub files: FilesConfig,
    /// Path to the base configuration inherited by this file.
    pub extend: Option<String>,
    /// File-matched settings applied over the base configuration.
    #[serde(deserialize_with = "deserialize_overrides")]
    pub overrides: Vec<toml::Table>,
    /// Run configured substitutions while skipping regular layout stages.
    pub replacement_only: bool,
}

/// Formatting policy for supported files embedded in literal `filecontents` environments.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EmbeddedFilecontents {
    /// Format only embedded BibTeX databases (`.bib`).
    #[default]
    Bibtex,
    /// Format every supported embedded file type.
    Supported,
    /// Preserve embedded file contents.
    Preserve,
}

/// Options for formatting files embedded in literal `filecontents` environments.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct EmbeddedConfig {
    /// Choose which supported embedded file types are formatted.
    pub filecontents: EmbeddedFilecontents,
}

/// Entry points and source encodings shared by the project's files.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    /// Explicit main document paths, when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mains: Option<Vec<PathBuf>>,
    /// Engine profile used to interpret source characters.
    pub engine: EngineProfile,
    /// Fallback encoding when neither the file nor its loader supplies one.
    pub encoding: Option<String>,
    /// Encoding overrides keyed by exact path or directory prefix ending in `/`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub encodings: BTreeMap<String, String>,
}

impl ProjectConfig {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Select an encoding by exact path, loader hint, longest directory prefix,
    /// then project default, in that order.
    pub fn codec<'a>(&'a self, path: &Path, loader: Option<&'a str>) -> Option<&'a str> {
        if self.encodings.is_empty() {
            return loader.or(self.encoding.as_deref());
        }
        let normalized;
        let key = if let Some(path) = path.to_str().filter(|path| !path.contains('\\')) {
            path
        } else {
            normalized = path.to_string_lossy().replace('\\', "/");
            &normalized
        };
        self.encodings
            .get(key)
            .map(String::as_str)
            .or(loader)
            .or_else(|| {
                self.encodings
                    .iter()
                    .filter(|(prefix, _)| prefix.ends_with('/') && key.starts_with(prefix.as_str()))
                    .max_by_key(|(prefix, _)| prefix.len())
                    .map(|(_, label)| label.as_str())
            })
            .or(self.encoding.as_deref())
    }
}

fn deserialize_overrides<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<toml::Table>, D::Error> {
    let rules = Vec::<toml::Table>::deserialize(deserializer)?;
    for (index, rule) in rules.iter().enumerate() {
        let mut settings = rule.clone();
        settings.remove("files");
        if settings.contains_key("project") {
            return Err(serde::de::Error::custom(format!(
                "overrides[{index}] cannot define project settings"
            )));
        }
        if settings.contains_key("extend") || settings.contains_key("overrides") {
            return Err(serde::de::Error::custom(format!(
                "overrides[{index}] cannot extend configs or define nested overrides"
            )));
        }
        Config::deserialize(toml::Value::Table(settings))
            .map_err(|e| serde::de::Error::custom(format!("overrides[{index}]: {e}")))?;
    }
    Ok(rules)
}

/// Persistent CLI results reused by later formatter invocations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct CacheConfig {
    /// Allow reuse of persistent results across formatter runs.
    pub enabled: bool,
    /// Override the persistent cache directory; the CLI supplies a platform
    /// default.
    pub directory: Option<PathBuf>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            directory: None,
        }
    }
}

/// A configuration decoding or validation failure with a user-facing explanation.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(pub String);

/// Validated settings together with the compiled patterns used by the formatter.
#[derive(Debug, Clone)]
pub struct CompiledConfig {
    /// Settings used to build this snapshot. Recompile after changing pattern definitions.
    pub config: Config,
    pub(crate) replacements: Arc<Vec<crate::replacements::CompiledReplacement>>,
    pub(crate) alignment: Arc<crate::alignment::CompiledAlignment>,
    pub(crate) text: Arc<crate::wrap::CompiledText>,
    pub(crate) syntax: Arc<crate::syntax::CompiledSyntax>,
}

/// Internal fragment types select which validated patterns a nested run needs.
#[derive(Clone, Copy)]
pub(crate) enum FragmentPolicy {
    MacroBody,
    DocstripStructure,
    DocstripCode,
    EmbeddedFile,
}

impl CompiledConfig {
    pub(crate) fn fragment(
        &self,
        policy: FragmentPolicy,
        settings: Config,
    ) -> Result<Self, ConfigError> {
        use FragmentPolicy::{DocstripCode, DocstripStructure, EmbeddedFile, MacroBody};
        let replacements = match policy {
            EmbeddedFile => {
                Arc::new(crate::replacements::compile(&settings.replacements).map_err(ConfigError)?)
            }
            _ => Arc::default(),
        };
        let text = match policy {
            MacroBody | DocstripStructure => Arc::new(
                crate::wrap::compile(&settings.wrap, &settings.sentences).map_err(ConfigError)?,
            ),
            DocstripCode | EmbeddedFile => Arc::clone(&self.text),
        };
        let alignment = match policy {
            MacroBody => Arc::new(crate::alignment::compile_for(&settings).map_err(ConfigError)?),
            _ => Arc::clone(&self.alignment),
        };
        if matches!(policy, DocstripStructure) {
            validate_environment_arguments(&settings)?;
        }
        // The fragment policies change command declarations and inference flags,
        // but none changes the patterns or special delimiters compiled by syntax.
        Ok(Self {
            config: settings,
            replacements,
            alignment,
            text,
            syntax: Arc::clone(&self.syntax),
        })
    }

    /// Share the validated syntax with the CLI's project dependency scanner.
    #[must_use]
    pub(crate) fn compiled_syntax(&self) -> &crate::syntax::CompiledSyntax {
        &self.syntax
    }

    /// Compatibility alias for [`Self::try_new`].
    ///
    /// # Errors
    /// Returns an error for invalid settings, patterns, or syntax definitions.
    pub fn new(config: Config) -> Result<Self, ConfigError> {
        Self::try_new(config)
    }

    /// Validate settings and compile the rules used by the formatter.
    ///
    /// # Errors
    /// Returns an error for invalid settings, patterns, or syntax definitions.
    pub fn try_new(config: Config) -> Result<Self, ConfigError> {
        for (name, width) in [
            ("layout.columns", Some(config.layout.columns)),
            ("tikz.columns", config.tikz.columns),
            ("math.columns", config.math.columns),
            ("comments.column", Some(config.comments.column)),
            ("comments.minimum-gap", Some(config.comments.minimum_gap)),
        ] {
            if width.is_some_and(|n| !(1..=1_000_000).contains(&n)) {
                return Err(ConfigError(format!("{name} must be between 1 and 1000000")));
            }
        }
        if config.files.threads == Some(0) {
            return Err(ConfigError("files.threads must be positive".into()));
        }
        if config.indent.width == 0 || config.indent.width > 256 {
            return Err(ConfigError("indent.width must be between 1 and 256".into()));
        }
        for (name, rule) in config
            .indent
            .rules
            .iter()
            .chain(config.indent.categories.iter())
        {
            if rule
                .indent
                .as_ref()
                .is_some_and(|s| !s.chars().all(|c| c == ' ' || c == '\t'))
            {
                return Err(ConfigError(format!(
                    "indent rule {name:?} must contain only spaces or tabs"
                )));
            }
            if rule.width.is_some_and(|w| w > 256) {
                return Err(ConfigError(format!(
                    "indent rule {name:?} width exceeds 256"
                )));
            }
        }
        if let Some(name) = config
            .alignment
            .fill_commands
            .iter()
            .find(|name| !matches!(name.as_str(), "hfill" | "hfil" | "dotfill" | "hrulefill"))
        {
            return Err(ConfigError(format!(
                "unsupported alignment.fill-commands entry {name:?}"
            )));
        }
        if let Some(name) = config
            .math
            .alignment
            .condition_separators
            .iter()
            .find(|name| name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphabetic()))
        {
            return Err(ConfigError(format!(
                "math.alignment.condition-separators requires command names without a backslash, got {name:?}"
            )));
        }
        validate_environment_arguments(&config)?;
        crate::bibtex::validate(&config.bibtex).map_err(ConfigError)?;
        crate::argument_layout::validate(&config.arguments).map_err(ConfigError)?;
        crate::math_layout::validate(&config.math).map_err(ConfigError)?;
        Ok(Self {
            replacements: Arc::new(
                crate::replacements::compile(&config.replacements).map_err(ConfigError)?,
            ),
            alignment: Arc::new(crate::alignment::compile_for(&config).map_err(ConfigError)?),
            text: Arc::new(
                crate::wrap::compile(&config.wrap, &config.sentences).map_err(ConfigError)?,
            ),
            syntax: Arc::new(crate::syntax::compile(&config.syntax).map_err(ConfigError)?),
            config,
        })
    }

    /// Apply inferred syntax while retaining all of this configuration's
    /// validated formatting rules. Taking only the changed fields avoids
    /// serializing unrelated settings during project preparation.
    ///
    /// # Errors
    /// Returns an error for invalid inferred syntax or environment arguments.
    pub fn with_project_syntax(
        &self,
        syntax_config: SyntaxConfig,
        protect: ProtectConfig,
    ) -> Result<Self, ConfigError> {
        let config = self.config.with_semantics(syntax_config, protect);
        // Syntax inferred from literal declarations uses the same validation as
        // user configuration. Other validated settings are unchanged.
        validate_environment_arguments(&config)?;
        let before = &self.config.syntax;
        let after = &config.syntax;
        let syntax = if before.command_pattern == after.command_pattern
            && before.environment_pattern == after.environment_pattern
            && before.condition_pattern == after.condition_pattern
            && before.item_pattern == after.item_pattern
            && before.argument_between == after.argument_between
            && before.special == after.special
        {
            Arc::clone(&self.syntax)
        } else {
            Arc::new(crate::syntax::compile(&config.syntax).map_err(ConfigError)?)
        };
        Ok(Self {
            config,
            replacements: Arc::clone(&self.replacements),
            alignment: Arc::clone(&self.alignment),
            text: Arc::clone(&self.text),
            syntax,
        })
    }
}

fn validate_environment_arguments(config: &Config) -> Result<(), ConfigError> {
    for (name, alias) in &config.syntax.environment_aliases {
        let spelling = format!("\\{name}");
        if name.is_empty()
            || crate::syntax::command_at(&spelling, 0).is_none_or(|(_, end)| end != spelling.len())
            || alias.environment.is_empty()
            || alias
                .environment
                .chars()
                .any(|c| c.is_whitespace() || "\\{}%#".contains(c))
        {
            return Err(ConfigError(format!("invalid environment alias {name:?}")));
        }
    }
    for (name, rule) in &config.syntax.commands {
        if let Some(signature) = &rule.signature {
            if rule.arguments.is_some() || rule.optional_arguments {
                return Err(ConfigError(format!(
                    "command signature for {name:?} cannot be combined with arguments or \
                        optional-arguments"
                )));
            }
            if crate::syntax::xparse::Signature::parse(signature)
                .is_none_or(|parsed| parsed.has_verbatim_body())
            {
                return Err(ConfigError(format!(
                    "invalid xparse command signature for {name:?}"
                )));
            }
        }
    }
    for (name, rule) in &config.syntax.environment_arguments {
        if rule.arguments > 256 {
            return Err(ConfigError(format!(
                "environment argument count for {name:?} exceeds 256"
            )));
        }
        if let Some(signature) = &rule.signature {
            if rule.arguments != 0 || rule.optional_arguments {
                return Err(ConfigError(format!(
                    "environment signature for {name:?} cannot be combined with arguments or \
                        optional-arguments"
                )));
            }
            let valid = if crate::syntax::xparse::extended(signature) {
                crate::syntax::xparse::Signature::parse(signature).is_some()
            } else {
                signature.len() <= 256
            };
            if !valid {
                return Err(ConfigError(format!(
                    "environment signature for {name:?} must use a valid xparse specification or \
                        at most 256 slots from m, o, O, p, g, l and d"
                )));
            }
        }
    }
    Ok(())
}

impl Config {
    // A project reader uses the syntax, protection and structural switches,
    // but never renders with the inferred settings. Strip layout-only tables
    // once before the declaration scanner starts producing snapshots.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn for_declaration_reader(&self) -> Self {
        let mut reader = self.fragment_settings(Vec::new());
        reader.overrides.clear();
        reader.files.exclude.clear();
        reader.indent.rules.clear();
        reader.indent.categories.clear();
        reader.alignment.environments.clear();
        reader.alignment.rules.clear();
        reader.alignment.dont_measure.clear();
        reader.alignment.dont_measure_rows.clear();
        reader.alignment.dont_measure_literals.clear();
        reader.wrap = crate::wrap::WrapConfig::default();
        reader.sentences = crate::wrap::SentenceConfig::default();
        reader.sentences.abbreviations.clear();
        reader.bibtex = crate::bibtex::BibtexConfig::default();
        reader.arguments.commands.clear();
        reader.arguments.rules.clear();
        reader
    }

    // Materialize the public, editable configuration without copying either
    // semantic domain before replacing it.
    pub(crate) fn with_semantics(&self, syntax: SyntaxConfig, protect: ProtectConfig) -> Self {
        self.with_domains(syntax, protect, self.replacements.clone())
    }

    pub(crate) fn fragment_settings(
        &self,
        replacements: Vec<crate::replacements::ReplacementConfig>,
    ) -> Self {
        self.with_domains(self.syntax.clone(), self.protect.clone(), replacements)
    }

    fn with_domains(
        &self,
        syntax: SyntaxConfig,
        protect: ProtectConfig,
        replacements: Vec<crate::replacements::ReplacementConfig>,
    ) -> Self {
        Self {
            syntax,
            protect,
            layout: self.layout.clone(),
            lists: self.lists.clone(),
            beamer: self.beamer.clone(),
            tikz: self.tikz.clone(),
            preamble: self.preamble.clone(),
            docinput_listing: self.docinput_listing,
            project: self.project.clone(),
            cache: self.cache.clone(),
            indent: self.indent.clone(),
            alignment: self.alignment.clone(),
            embedded: self.embedded.clone(),
            bibtex: self.bibtex.clone(),
            code: self.code.clone(),
            math: self.math.clone(),
            trees: self.trees.clone(),
            arguments: self.arguments.clone(),
            wrap: self.wrap.clone(),
            sentences: self.sentences.clone(),
            whitespace: self.whitespace.clone(),
            comments: self.comments.clone(),
            output: self.output.clone(),
            breaks: self.breaks.clone(),
            replacements,
            files: self.files.clone(),
            extend: self.extend.clone(),
            overrides: self.overrides.clone(),
            replacement_only: self.replacement_only,
        }
    }

    /// Return an editable TOML configuration containing the stable built-in
    /// settings. Automatically maintained lists stay omitted so later package
    /// support additions continue to apply to generated configurations.
    ///
    /// # Errors
    /// Returns an error if the default settings cannot be represented as TOML.
    pub fn default_toml() -> Result<String, ConfigError> {
        let mut value = Self::default().document()?;
        let root = value
            .as_table_mut()
            .ok_or_else(|| ConfigError("expected a configuration table".into()))?;
        root.insert(
            "project".into(),
            toml::Value::try_from(ProjectConfig::default())
                .map_err(|error| ConfigError(error.to_string()))?,
        );
        for (section, field) in [
            ("alignment", "environments"),
            ("syntax", "list-environments"),
            ("protect", "environments"),
            ("arguments", "commands"),
            ("protect", "commands"),
            ("protect", "file-contents"),
            ("protect", "no-indent-blocks"),
            ("sentences", "abbreviations"),
        ] {
            if let Some(table) = root.get_mut(section).and_then(toml::Value::as_table_mut) {
                table.remove(field);
            }
        }
        for key in ["overrides", "replacements"] {
            root.remove(key);
        }
        omit_empty_config_tables(&mut value);
        let root = value
            .as_table_mut()
            .ok_or_else(|| ConfigError("expected a configuration table".into()))?;
        let mut output = String::from(
            "# tift configuration. Unspecified settings use built-in defaults.\n# Built-in \
                command, environment and abbreviation lists stay dynamic.\n# Explicit arrays \
                replace their inherited lists.\n\n",
        );
        for key in ["extend", "replacement-only"] {
            if let Some(value) = root.remove(key) {
                append_config_section(&mut output, key, value)?;
            }
        }
        for (name, description) in [
            ("layout", "Layout"),
            ("lists", "Lists"),
            ("beamer", "Beamer"),
            ("tikz", "TikZ and PGFPlots"),
            ("preamble", "Preamble"),
            ("indent", "Indentation"),
            ("whitespace", "Whitespace cleanup"),
            ("output", "File endings"),
            ("breaks", "Structural line breaks"),
            ("wrap", "Paragraph wrapping"),
            ("comments", "Comment layout"),
            ("sentences", "Sentence boundaries"),
            ("arguments", "Command argument layout"),
            ("alignment", "Table and equation alignment"),
            ("math", "Mathematical layout"),
            ("trees", "Bracket tree layout"),
            ("code", "Package source and algorithm layout"),
            ("embedded", "Embedded file formatting"),
            ("bibtex", "Bibliography layout and optional data cleanup"),
            (
                "project",
                "TeX engine for the whole project; auto reads the root's % !TeX program",
            ),
            ("syntax", "Source recognition and custom grammar"),
            ("protect", "Literal source and conservative parsing"),
            ("files", "Project file selection and workers"),
            ("cache", "Persistent formatter cache"),
        ] {
            if let Some(value) = root.remove(name) {
                output.push_str("# ");
                output.push_str(description);
                output.push('\n');
                append_config_section(&mut output, name, value)?;
            }
        }
        for (name, value) in std::mem::take(root) {
            append_config_section(&mut output, &name, value)?;
        }
        Ok(output)
    }

    /// Parse settings and fill omitted fields with their defaults.
    ///
    /// # Errors
    /// Returns an error for malformed TOML or fields that cannot be decoded.
    pub fn from_toml(source: &str) -> Result<Self, ConfigError> {
        let value: toml::Value = toml::from_str(source).map_err(|e| ConfigError(e.to_string()))?;
        Self::from_value(value)
    }

    /// Serialize these settings as a TOML value.
    ///
    /// # Errors
    /// Returns an error for values that TOML cannot represent.
    pub fn document(&self) -> Result<toml::Value, ConfigError> {
        toml::Value::try_from(self).map_err(|e| ConfigError(e.to_string()))
    }

    /// Overlay a TOML value on the built-in settings.
    ///
    /// # Errors
    /// Returns an error if the defaults cannot be serialized or the merged
    /// value contains unknown fields or incompatible values.
    pub fn from_value(value: toml::Value) -> Result<Self, ConfigError> {
        if value
            .get("syntax")
            .and_then(|syntax| syntax.get("engine"))
            .is_some()
        {
            return Err(ConfigError(
                "syntax.engine is not supported; set project.engine outside [[overrides]]".into(),
            ));
        }
        let mut defaults = Self::default().document()?;
        merge_values(&mut defaults, value);
        Self::deserialize(defaults).map_err(|e| ConfigError(e.to_string()))
    }
}

fn omit_empty_config_tables(value: &mut toml::Value) {
    if let Some(table) = value.as_table_mut() {
        for (_, child) in table.iter_mut() {
            omit_empty_config_tables(child);
        }
        table.retain(|_, child| child.as_table().is_none_or(|table| !table.is_empty()));
    }
}

fn append_config_section(
    output: &mut String,
    name: &str,
    value: toml::Value,
) -> Result<(), ConfigError> {
    let section = toml::Table::from_iter([(name.into(), value)]);
    output.push_str(
        &toml::to_string_pretty(&section).map_err(|error| ConfigError(error.to_string()))?,
    );
    output.push('\n');
    Ok(())
}

/// Tables merge recursively; scalars and arrays replace their inherited value.
pub fn merge_values(base: &mut toml::Value, overlay: toml::Value) {
    merge_table_values(base, overlay);
}

fn merge_table_values(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base), toml::Value::Table(overlay)) => {
            for (key, value) in overlay {
                if let Some(current) = base.get_mut(&key) {
                    merge_table_values(current, value);
                } else {
                    base.insert(key, value);
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

/// Characters emitted for one indentation level.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum IndentStyle {
    /// Use the configured number of ASCII spaces.
    #[default]
    Spaces,
    /// Use a single tab for each level.
    Tabs,
}

/// Indentation defaults and construct-specific exceptions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct IndentConfig {
    /// Characters to use when a rule has no literal indentation string.
    pub style: IndentStyle,
    /// Spaces per indentation level in spaces mode.
    pub width: usize,
    /// Indent content under bibliography item markers.
    pub bibliography_items: bool,
    /// Indent nested `algpseudocode` statements.
    pub algpseudocode: bool,
    /// Indent balanced subproofs in the Fitch package's `fitchproof` environment.
    pub fitchproof: bool,
    /// Optional ceiling on generated indentation width.
    pub maximum: Option<usize>,
    /// Indentation overrides by construct name, ahead of category defaults.
    pub rules: BTreeMap<String, IndentRule>,
    /// Indentation overrides shared by constructs in a category.
    pub categories: BTreeMap<String, IndentRule>,
}

impl Default for IndentConfig {
    fn default() -> Self {
        let mut categories = BTreeMap::new();
        for name in ["command", "group"] {
            categories.insert(
                name.into(),
                IndentRule {
                    additional: false,
                    ..Default::default()
                },
            );
        }
        let mut rules = BTreeMap::new();
        for name in ["begingroup", "bgroup"] {
            rules.insert(name.into(), IndentRule::default());
        }
        rules.insert(
            "document".into(),
            IndentRule {
                additional: false,
                ..Default::default()
            },
        );
        Self {
            style: IndentStyle::Spaces,
            width: 2,
            bibliography_items: true,
            algpseudocode: true,
            fitchproof: true,
            maximum: None,
            rules,
            categories,
        }
    }
}

/// The extra indentation contributed by one enclosing construct.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct IndentRule {
    /// Whether this construct contributes an indentation unit at all.
    pub additional: bool,
    /// Literal indentation unit, overriding the character style and width.
    pub indent: Option<String>,
    /// Number of spaces when no literal unit is set and spaces are selected.
    pub width: Option<usize>,
}
impl Default for IndentRule {
    fn default() -> Self {
        Self {
            additional: true,
            indent: None,
            width: None,
        }
    }
}

impl IndentConfig {
    pub(crate) fn unit_with_spaces<'a>(
        &'a self,
        category: &str,
        name: &str,
        spaces: &'a str,
    ) -> &'a str {
        let rule = self
            .rules
            .get(name)
            .or_else(|| self.categories.get(category));
        if rule.is_some_and(|rule| !rule.additional) {
            return "";
        }
        if let Some(value) = rule.and_then(|rule| rule.indent.as_deref()) {
            return value;
        }
        match self.style {
            IndentStyle::Spaces => {
                &spaces[..rule.and_then(|rule| rule.width).unwrap_or(self.width)]
            }
            IndentStyle::Tabs => "\t",
        }
    }

    /// Returns the indentation contributed by `name`, falling back to `category` and the defaults.
    #[must_use]
    pub fn unit(&self, category: &str, name: &str) -> String {
        let rule = self
            .rules
            .get(name)
            .or_else(|| self.categories.get(category));
        if rule.is_some_and(|r| !r.additional) {
            return String::new();
        }
        if let Some(value) = rule.and_then(|r| r.indent.as_ref()) {
            return value.clone();
        }
        match self.style {
            IndentStyle::Spaces => " ".repeat(rule.and_then(|r| r.width).unwrap_or(self.width)),
            IndentStyle::Tabs => "\t".into(),
        }
    }
}

/// Cleanup of unprotected whitespace and blank lines.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Each switch controls a separate whitespace normalization rule in the public config schema."
)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct WhitespaceConfig {
    /// Use one space after commas in recognized theindex page lists.
    #[serde(rename = "index-pages")]
    pub index_page_spacing: bool,
    /// Reduce runs of spaces in eligible prose to a single space.
    pub collapse_spaces: bool,
    /// Normalize spaces around prose dashes and inside directional quotes.
    pub normalize_punctuation: bool,
    /// Separate Han characters from adjacent letters and digits in prose.
    pub pangu: bool,
    /// Remove whitespace at the ends of eligible lines.
    #[serde(rename = "trim-trailing")]
    pub remove_trailing: bool,
    /// Apply whitespace cleanup before layout as well as during final cleanup.
    pub cleanup_stage: CleanupStage,
    /// Limit on consecutive blank lines.
    #[serde(rename = "max-blank-lines")]
    pub blank_lines: BlankLines,
}

/// Maximum run of blank lines retained by whitespace cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BlankLines {
    /// Preserve runs of any length.
    Unlimited,
    /// Keep at most this many consecutive blank lines.
    #[serde(untagged)]
    Limit(usize),
}

impl BlankLines {
    pub(crate) const fn limit(self) -> Option<usize> {
        match self {
            Self::Limit(limit) => Some(limit),
            Self::Unlimited => None,
        }
    }
}
impl Default for WhitespaceConfig {
    fn default() -> Self {
        Self {
            index_page_spacing: false,
            collapse_spaces: true,
            normalize_punctuation: false,
            pangu: false,
            remove_trailing: true,
            cleanup_stage: CleanupStage::After,
            blank_lines: BlankLines::Limit(2),
        }
    }
}

/// Newline conventions for the completed file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct OutputConfig {
    /// Encoding of physical line breaks in formatted text.
    pub line_ending: LineEnding,
    /// Whether the output ends in a line break.
    pub final_newline: FinalNewline,
}

/// Options for the layout of comments.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct CommentConfig {
    /// Wrap eligible comment paragraphs to the configured width.
    pub wrap: bool,
    /// Position trailing comments relative to the code they follow.
    pub alignment: CommentAlignment,
    /// One-based target column for the comment marker in column mode.
    pub column: usize,
    /// Minimum number of spaces before the comment marker in column mode.
    pub minimum_gap: usize,
}
impl Default for CommentConfig {
    fn default() -> Self {
        Self {
            wrap: false,
            alignment: CommentAlignment::Preserve,
            column: 60,
            minimum_gap: 2,
        }
    }
}
/// Physical representation of a line break.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum LineEnding {
    /// Retain existing line endings and derive new ones from the source.
    #[default]
    Preserve,
    /// Use a line feed (`\n`).
    Lf,
    /// Use a carriage return followed by a line feed (`\r\n`).
    Crlf,
}
/// Policy for the terminator of the last physical line.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FinalNewline {
    /// Follow the presence or absence of a final newline in the input.
    Preserve,
    /// End the formatted file with a newline.
    #[default]
    Always,
    /// Omit the final newline.
    Never,
}

/// Whitespace requested at a structural boundary.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum BreakMode {
    /// Leave the boundary unchanged.
    #[default]
    Preserve,
    /// Join adjacent material without removing a newline owned by a comment.
    Join,
    /// Ensure the following material starts on a new line.
    Line,
    /// Insert `%` before a new line break to suppress its TeX space.
    CommentLine,
    /// Ensure at least one blank line separates the two sides.
    BlankLine,
    /// Normalize the boundary to one blank line, shortening longer runs.
    ResetBlankLine,
}

/// Line-break policies at individual positions of a construct.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct BoundaryRules {
    /// Immediately before the opener.
    pub begin: BreakMode,
    /// Between the opener and the body.
    pub body: BreakMode,
    /// Immediately before the closing construct.
    pub end: BreakMode,
    /// Immediately after the closing construct.
    pub after: BreakMode,
    /// Between successive rows in the body.
    pub row: BreakMode,
    /// Immediately before an `\else` branch marker.
    pub else_begin: BreakMode,
    /// Immediately after an `\else` branch marker.
    pub else_after: BreakMode,
    /// Immediately before an `\or` branch marker.
    pub or_begin: BreakMode,
    /// Immediately after an `\or` branch marker.
    pub or_after: BreakMode,
}

/// Structural line breaks, from construct defaults to named overrides.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct BreakConfig {
    /// Enable structural line breaking.
    pub enabled: bool,
    /// Put adjacent `\cmidrule` commands on separate lines.
    pub split_cmidrules: bool,
    /// Overrides shared by all constructs in a category.
    pub categories: BTreeMap<String, BoundaryRules>,
    /// Overrides by construct name, ahead of category defaults.
    pub rules: BTreeMap<String, BoundaryRules>,
}
impl Default for BreakConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            split_cmidrules: false,
            categories: BTreeMap::new(),
            rules: BTreeMap::new(),
        }
    }
}

pub(crate) fn matrix_environment(name: &str) -> bool {
    matches!(
        name.strip_suffix('*').unwrap_or(name),
        "matrix" | "pmatrix" | "bmatrix" | "Bmatrix" | "vmatrix" | "Vmatrix" | "smallmatrix"
    )
}

impl BreakConfig {
    /// Looks up the named, category, then built-in rule; disabled breaks have no rule.
    #[must_use]
    pub fn rule(&self, category: &str, name: &str) -> Option<&BoundaryRules> {
        if !self.enabled {
            return None;
        }
        self.rules
            .get(name)
            .or_else(|| self.categories.get(category))
            .or_else(|| {
                if category == "loop" {
                    static LOOP: BoundaryRules = BoundaryRules {
                        begin: BreakMode::Line,
                        body: BreakMode::Line,
                        end: BreakMode::Line,
                        after: BreakMode::Line,
                        row: BreakMode::Preserve,
                        else_begin: BreakMode::Preserve,
                        else_after: BreakMode::Preserve,
                        or_begin: BreakMode::Preserve,
                        or_after: BreakMode::Preserve,
                    };
                    Some(&LOOP)
                } else if category == "environment" {
                    static ENVIRONMENT: BoundaryRules = BoundaryRules {
                        begin: BreakMode::Preserve,
                        body: BreakMode::Line,
                        end: BreakMode::Line,
                        after: BreakMode::Preserve,
                        row: BreakMode::Line,
                        else_begin: BreakMode::Preserve,
                        else_after: BreakMode::Preserve,
                        or_begin: BreakMode::Preserve,
                        or_after: BreakMode::Preserve,
                    };
                    static DOCUMENT: BoundaryRules = BoundaryRules {
                        row: BreakMode::Preserve,
                        ..ENVIRONMENT
                    };
                    Some(if name == "document" {
                        &DOCUMENT
                    } else {
                        &ENVIRONMENT
                    })
                } else if category == "item" {
                    static ITEM: BoundaryRules = BoundaryRules {
                        begin: BreakMode::Line,
                        body: BreakMode::Preserve,
                        end: BreakMode::Preserve,
                        after: BreakMode::Preserve,
                        row: BreakMode::Preserve,
                        else_begin: BreakMode::Preserve,
                        else_after: BreakMode::Preserve,
                        or_begin: BreakMode::Preserve,
                        or_after: BreakMode::Preserve,
                    };
                    Some(&ITEM)
                } else {
                    None
                }
            })
    }
}

/// Where this physical file stops executing in a verified project document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProjectDocumentEnd {
    /// The root input call whose descendant closes the document.
    Root(usize),
    /// An intermediate input call on the same inclusion chain.
    Loader(usize),
    /// The terminator matching the root's opener.
    Child(usize),
}

/// Character reading rules for the selected `TeX` engine.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum EngineProfile {
    /// Read a leading `% !TeX program` directive and fall back to `Common`.
    #[default]
    Auto,
    /// Use the shared character reading rules across engines.
    Common,
    /// Interpret character escapes using `pdfTeX` rules.
    #[serde(alias = "pdflatex")]
    PdfTeX,
    /// Interpret character escapes using `XeTeX` rules.
    #[serde(alias = "xelatex")]
    XeTeX,
    /// Interpret character escapes using `LuaTeX` rules.
    #[serde(alias = "lualatex")]
    LuaTeX,
}

/// Rules for recognizing source structure, including declarations imported from project files.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct SyntaxConfig {
    /// Recognize literal `\foreach` loops using the built-in loop grammar.
    pub foreach: bool,
    /// Command names that introduce list items, without the leading backslash.
    pub items: Vec<String>,
    /// Environment names in which list items are recognized.
    pub list_environments: Vec<String>,
    /// Recognize additional list environments from their declarations.
    pub infer_list_environments: bool,
    /// Resource suffixes omitted from project input/include declaration imports.
    /// An empty list allows TeX source with any filename extension.
    pub input_ignore_extensions: Option<Vec<String>>,
    /// Additional command names that open TeX conditionals.
    pub conditions: Vec<String>,
    /// Heading levels and indentation rules keyed by command name.
    pub headings: BTreeMap<String, HeadingRule>,
    /// Argument and protection rules keyed by command name.
    pub commands: BTreeMap<String, CommandRule>,
    /// Header argument specifications keyed by environment name.
    pub environment_arguments: BTreeMap<String, EnvironmentArguments>,
    /// Literal control sequences that open or close an environment.
    pub environment_aliases: BTreeMap<String, EnvironmentAlias>,
    /// Project declarations retain source precedence; never serialized as user
    /// settings.
    #[serde(skip)]
    pub inferred_environment_aliases: BTreeMap<String, EnvironmentAlias>,
    /// Source-order project imports, anchored to loader occurrences across edits.
    #[serde(skip)]
    pub environment_alias_events: Vec<EnvironmentAliasEvent>,
    /// Environment header arguments inferred from declarations rather than user settings.
    #[serde(skip)]
    pub inferred_environment_arguments: BTreeMap<String, EnvironmentArguments>,
    /// Changes to environment header arguments in project import order.
    #[serde(skip)]
    pub environment_argument_events: Vec<EnvironmentArgumentEvent>,
    /// Changes to verbatim environment readers in project import order.
    #[serde(skip)]
    pub verbatim_environment_events: Vec<VerbatimEnvironmentEvent>,
    /// Package loads visible at file entry or after a project input.
    #[serde(skip)]
    pub package_load_events: Vec<PackageLoadEvent>,
    /// Document boundary established from the expanded project.
    #[serde(skip)]
    pub project_document_end: Option<ProjectDocumentEnd>,
    /// Active shortvrb delimiter inherited from the manual's preamble.
    #[serde(skip)]
    pub entry_short_verbs: Vec<char>,
    #[serde(skip)]
    #[doc(hidden)]
    pub verb_reader_events: Vec<VerbReaderEvent>,
    /// Command bindings visible at file entry or after a project input.
    #[serde(skip)]
    pub command_import_events: Vec<CommandImportEvent>,
    /// Table column definitions visible at file entry or after a project input.
    #[serde(skip)]
    pub column_import_events: Vec<ColumnImportEvent>,
    /// Custom delimited blocks recognized alongside built-in constructs.
    pub special: Vec<SpecialRule>,
    /// Regular expression selecting command names for argument matching.
    pub command_pattern: Option<String>,
    /// Regular expression selecting environment names eligible for indentation.
    pub environment_pattern: Option<String>,
    /// Regular expression recognizing additional conditional command names.
    pub condition_pattern: Option<String>,
    /// Regular expression recognizing additional list-item command names.
    pub item_pattern: Option<String>,
    /// Regular expression matching separators allowed between command arguments.
    pub argument_between: Option<String>,
}
impl SyntaxConfig {
    pub(crate) fn may_translate_fragment(&self, fragment: &str) -> bool {
        crate::source::character_reader::CharacterState::imported_sequence(
            self.verb_reader_events
                .iter()
                .filter_map(|event| event.characters.as_deref()),
            fragment,
        )
    }

    pub(crate) fn has_character_imports(&self) -> bool {
        self.verb_reader_events
            .iter()
            .any(|event| event.characters.is_some())
    }
}

impl Default for SyntaxConfig {
    fn default() -> Self {
        let mut headings = BTreeMap::new();
        for (i, name) in [
            "part",
            "chapter",
            "section",
            "subsection",
            "subsubsection",
            "paragraph",
            "subparagraph",
        ]
        .iter()
        .enumerate()
        {
            headings.insert(
                (*name).into(),
                HeadingRule {
                    level: i + 1,
                    indent: false,
                },
            );
        }
        Self {
            foreach: true,
            items: vec!["item".into()],
            list_environments: [
                "itemize",
                "enumerate",
                "description",
                "list",
                "itemize*",
                "enumerate*",
                "description*",
            ]
            .into_iter()
            .chain(crate::packages::default_list_environments())
            .map(String::from)
            .collect(),
            infer_list_environments: true,
            input_ignore_extensions: None,
            conditions: Vec::new(),
            headings,
            commands: BTreeMap::new(),
            environment_arguments: BTreeMap::new(),
            environment_aliases: BTreeMap::new(),
            inferred_environment_aliases: BTreeMap::new(),
            environment_alias_events: Vec::new(),
            inferred_environment_arguments: BTreeMap::new(),
            environment_argument_events: Vec::new(),
            verbatim_environment_events: Vec::new(),
            package_load_events: Vec::new(),
            project_document_end: None,
            entry_short_verbs: Vec::new(),
            verb_reader_events: Vec::new(),
            command_import_events: Vec::new(),
            column_import_events: Vec::new(),
            special: Vec::new(),
            command_pattern: None,
            environment_pattern: None,
            condition_pattern: None,
            item_pattern: None,
            argument_between: None,
        }
    }
}

/// Position and indentation of a heading in the document hierarchy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct HeadingRule {
    /// Hierarchy level; smaller values denote outer headings.
    pub level: usize,
    /// Indent the content following this heading within its section.
    pub indent: bool,
}
impl Default for HeadingRule {
    fn default() -> Self {
        Self {
            level: 1,
            indent: false,
        }
    }
}

/// Describes how the formatter reads a command invocation and protects its contents.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, Hash)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct CommandRule {
    /// Explicit argument signature, used in place of the count and optional-argument flag.
    pub signature: Option<String>,
    /// Number of mandatory arguments when specified without a signature.
    pub arguments: Option<usize>,
    /// Recognize a leading bracketed argument when no signature is supplied.
    pub optional_arguments: bool,
    /// Read this invocation as an inline verbatim command.
    pub verbatim: bool,
    /// Protect the command's body from ordinary formatting.
    pub preserve_body: bool,
}

/// Argument specification that separates an environment header from its body.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, Hash)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct EnvironmentArguments {
    /// Number of mandatory arguments in the count-based specification.
    pub arguments: usize,
    /// Accept one leading bracketed argument before the mandatory arguments.
    pub optional_arguments: bool,
    /// Ordered slots or an xparse specification, used instead of the count and flag.
    pub signature: Option<String>,
}

/// An environment boundary spelled as a control sequence.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct EnvironmentAlias {
    /// Name of the environment opened or closed by the alias.
    pub environment: String,
    /// `true` for an opening boundary, `false` for a closing boundary.
    pub begin: bool,
}

/// Environment alias bindings imported at one point in a source file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct EnvironmentAliasEvent {
    /// Byte offset of the change in the original source.
    pub at: usize,
    /// Loader command name and its zero-based occurrence among loaders of that name.
    pub loader: Option<(String, usize)>,
    /// Changes keyed by control sequence; `None` clears the known alias.
    pub aliases: BTreeMap<String, Option<EnvironmentAlias>>,
}

/// Environment header signatures imported at one point in a source file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct EnvironmentArgumentEvent {
    /// Byte offset of the change in the original source.
    pub at: usize,
    /// Loader command name and its zero-based occurrence among loaders of that name.
    pub loader: Option<(String, usize)>,
    /// Changes keyed by environment name; `None` clears the known signature.
    pub arguments: BTreeMap<String, Option<EnvironmentArguments>>,
}

/// Where a verbatim environment reader accepts its closing delimiter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VerbatimTerminator {
    /// The delimiter may occur within a line of text.
    AnyPosition,
    /// The delimiter must appear on its own line, starting in the first column.
    UnindentedLine,
    /// The delimiter must appear on its own line, with optional leading indentation.
    IndentedLine,
}

/// Verbatim reader declarations imported at one point in a source file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct VerbatimEnvironmentEvent {
    /// Byte offset of the change in the original source.
    pub at: usize,
    /// Loader command name and its zero-based occurrence among loaders of that name.
    pub loader: Option<(String, usize)>,
    /// Closing rules keyed by environment name; `None` clears the known verbatim reader.
    pub environments: BTreeMap<String, Option<VerbatimTerminator>>,
}

/// Package loads imported at one point in a source file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct PackageLoadEvent {
    /// Byte offset of the change in the original source.
    pub at: usize,
    /// Loader command name and its zero-based occurrence among loaders of that name.
    pub loader: Option<(String, usize)>,
    /// `true` for a definite package load, `false` for a possible load.
    pub packages: BTreeMap<String, bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[doc(hidden)]
pub struct VerbReaderEvent {
    pub(crate) at: usize,
    pub(crate) loader: Option<(String, usize)>,
    pub(crate) characters: Option<Box<crate::source::character_reader::CharacterState>>,
    pub(crate) active: Option<Vec<(String, bool)>>,
    pub(crate) short_verbs: Option<Vec<char>>,
}

/// Argument, wrapper, and scope information exported by a command declaration.
#[expect(
    clippy::struct_excessive_bools,
    reason = "These flags describe independent command semantics imported from configuration."
)]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImportedCommand {
    /// Known argument specification, if one could be inferred.
    pub arguments: Option<EnvironmentArguments>,
    /// Whether the command treats its arguments as literal data.
    pub literal_arguments: bool,
    /// Bit mask identifying individual argument slots treated as literal data.
    #[serde(default)]
    pub literal_slots: u16,
    /// Whether the wrapper has no net effect on the environment stack.
    pub neutral_environment_wrapper: bool,
    /// Whether the neutral wrapper can be composed into another inferred wrapper.
    #[serde(default)]
    pub composable_environment_wrapper: bool,
    /// Whether the binding survives the end of the current TeX group.
    pub global: bool,
}

/// Table column type definitions imported at one point in a source file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct ColumnImportEvent {
    /// Byte offset of the change in the original source.
    pub at: usize,
    /// Loader command name and its zero-based occurrence among loaders of that name.
    pub loader: Option<(String, usize)>,
    /// Replacement text keyed by declared column name; `None` means no known expansion.
    pub columns: BTreeMap<String, Option<String>>,
}

/// Command bindings imported at one point in a source file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct CommandImportEvent {
    /// Byte offset of the change in the original source.
    pub at: usize,
    /// Loader command name and its zero-based occurrence among loaders of that name.
    pub loader: Option<(String, usize)>,
    /// Imported bindings keyed by command name.
    pub commands: BTreeMap<String, ImportedCommand>,
}

impl EnvironmentArguments {
    pub(crate) fn slots(&self) -> impl Iterator<Item = u8> + '_ {
        self.signature
            .as_deref()
            .into_iter()
            .flat_map(str::bytes)
            .chain(
                std::iter::once(b'o')
                    .filter(|_| self.signature.is_none() && self.optional_arguments),
            )
            .chain(std::iter::repeat_n(
                b'm',
                if self.signature.is_none() {
                    self.arguments
                } else {
                    0
                },
            ))
    }
}

/// Delimiters and parsing behavior for a custom block.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, Hash)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct SpecialRule {
    /// Name assigned to matching blocks in the syntax tree.
    pub name: String,
    /// Opening delimiter text or pattern.
    pub begin: String,
    /// Closing delimiter text or pattern.
    pub end: String,
    /// Delimiters that mark transitions within an open block.
    #[serde(deserialize_with = "deserialize_middle")]
    pub middle: Vec<String>,
    /// Interpret delimiters as regular expressions rather than literal strings.
    pub regex: bool,
    /// Allow a block of this kind to open inside another of the same kind.
    pub nested: bool,
    /// Protect the delimited region as verbatim source.
    pub verbatim: bool,
}

fn deserialize_middle<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Middle {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Middle::deserialize(deserializer)? {
        Middle::One(pattern) => vec![pattern],
        Middle::Many(patterns) => patterns,
    })
}

/// Source regions that ordinary layout passes must leave intact.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ProtectConfig {
    /// Environments whose contents are read as verbatim material.
    pub environments: Vec<String>,
    /// Command names whose invocations use an inline verbatim reader.
    pub commands: Vec<String>,
    /// Block names used in paired comment markers such as `% \begin{noindent}`.
    pub no_indent_blocks: Vec<String>,
    /// Environments that write their contents to a file and preserve the payload.
    pub file_contents: Vec<String>,
    /// Protect source whose tokenization depends on changes to TeX category codes.
    pub dynamic_catcodes: bool,
    /// Protect branches that a known TeX conditional skips.
    pub inactive_branches: bool,
}
impl Default for ProtectConfig {
    fn default() -> Self {
        Self {
            environments: [
                "verb",
                "verbatim",
                "verbatim*",
                "Verbatim",
                "Verbatim*",
                "BVerbatim",
                "LVerbatim",
                "lstlisting",
                "minted",
                "comment",
            ]
            .into_iter()
            .chain(crate::packages::verbatim_environments())
            .map(String::from)
            .collect(),
            commands: ["verb", "lstinline", "mintinline", "mint", "tcboxverb"]
                .map(String::from)
                .to_vec(),
            no_indent_blocks: ["noindent", "cmhtest"].map(String::from).to_vec(),
            file_contents: ["filecontents", "filecontents*"].map(String::from).to_vec(),
            dynamic_catcodes: true,
            inactive_branches: true,
        }
    }
}

/// Input selection and worker settings for the CLI.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct FilesConfig {
    /// Gitignore-style patterns for excluding paths from formatting.
    pub exclude: Vec<String>,
    /// Configured worker count; `None` leaves thread selection to the CLI.
    pub threads: Option<usize>,
}

/// Controls line breaks between recognized preamble declarations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreambleGroups {
    /// Leave declaration boundaries to the general layout rules.
    #[default]
    Preserve,
    /// Separate declaration families with blank lines when allowed.
    Separate,
    /// Normalize group boundaries and remove blank lines within each family.
    Compact,
}
/// Selects when the formatter cleans up whitespace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CleanupStage {
    /// Run cleanup after layout.
    #[default]
    After,
    /// Run cleanup before and after layout.
    Both,
}
/// Alignment policy for trailing comments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommentAlignment {
    /// Skip trailing comment alignment.
    #[default]
    Preserve,
    /// Align consecutive comments at the same indentation after the widest code line.
    Group,
    /// Aim for a fixed column while respecting the minimum gap after code.
    Column,
}
/// Selects which `pgfplots` data tables receive column alignment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlotTables {
    /// Skip data table alignment.
    Preserve,
    /// Align only tables embedded directly in plots.
    Inline,
    /// Align only tables loaded into named commands.
    Named,
    /// Align both inline and named tables.
    #[default]
    All,
}
/// Width settings shared by layout passes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct LayoutConfig {
    /// Default target line width in display columns.
    pub columns: usize,
}
impl Default for LayoutConfig {
    fn default() -> Self {
        Self { columns: 88 }
    }
}
/// Default and per-list policies for laying out item labels.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ListConfig {
    /// Default layout of labels and their item bodies.
    pub labels: crate::wrap::LabelMode,
    /// Overrides keyed by list environment name.
    pub rules: BTreeMap<String, ListRule>,
}
impl Default for ListConfig {
    fn default() -> Self {
        Self {
            labels: crate::wrap::LabelMode::Inline,
            rules: BTreeMap::new(),
        }
    }
}
/// Layout of the source preceding `\begin{document}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct PreambleConfig {
    /// Apply indentation rules to the preamble.
    pub indent: bool,
    /// Spacing between families of preamble declarations.
    pub groups: PreambleGroups,
}
impl Default for PreambleConfig {
    fn default() -> Self {
        Self {
            indent: false,
            groups: PreambleGroups::Preserve,
        }
    }
}
/// Overrides for the layout of a list.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ListRule {
    /// Override the default list label layout.
    pub labels: Option<crate::wrap::LabelMode>,
}
/// Overrides for a named `Beamer` construct.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BeamerRule {
    /// Override indentation for this construct.
    pub indent: Option<bool>,
    /// Override the layout of overlay and body columns.
    pub alignment: Option<crate::alignment::BeamerLayout>,
    /// Override automatic line breaks for this construct.
    pub breaks: Option<bool>,
}
/// Layout of `Beamer` constructs and overlays.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct BeamerConfig {
    /// Enable `Beamer`-specific formatting.
    pub enabled: bool,
    /// Indent eligible `Beamer` bodies.
    pub indent: bool,
    /// Default alignment of overlay specifications and command bodies.
    pub alignment: crate::alignment::BeamerLayout,
    /// Apply `Beamer`-specific line break rules.
    pub breaks: bool,
    /// Overrides keyed by construct name.
    pub rules: BTreeMap<String, BeamerRule>,
}
impl Default for BeamerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            indent: true,
            alignment: crate::alignment::BeamerLayout::Compact,
            breaks: true,
            rules: BTreeMap::new(),
        }
    }
}
/// Layout of `TikZ` graphics and embedded plots.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct TikzConfig {
    /// Enable `TikZ`-specific formatting.
    pub enabled: bool,
    /// Override `layout.columns` for graphics layout.
    pub columns: Option<usize>,
    /// Normalize spacing in recognized graphics syntax.
    pub spacing: bool,
    /// Allow graphics alignment when the global alignment pass is enabled.
    pub alignment: bool,
    /// Line-breaking policy for paths.
    pub paths: crate::argument_layout::ArgumentsMode,
    /// Layout policy for lists in `\foreach` loops.
    pub foreach_lists: crate::argument_layout::ForeachListMode,
    /// Layout policy for diagram arrow arguments.
    pub diagram_arrows: crate::argument_layout::ArgumentsMode,
    /// Layout of plot coordinates, data tables, and panels.
    pub pgfplots: PgfplotsConfig,
}
impl Default for TikzConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            columns: None,
            spacing: true,
            alignment: true,
            paths: crate::argument_layout::ArgumentsMode::Preserve,
            foreach_lists: crate::argument_layout::ForeachListMode::Preserve,
            diagram_arrows: crate::argument_layout::ArgumentsMode::Expand,
            pgfplots: PgfplotsConfig::default(),
        }
    }
}
/// Formatting options for `pgfplots` constructs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct PgfplotsConfig {
    /// Layout policy for coordinate lists.
    pub coordinates: crate::argument_layout::ArgumentsMode,
    /// Data tables eligible for column alignment.
    pub tables: PlotTables,
    /// Indent plot panel contents.
    pub indent_panels: bool,
}
impl Default for PgfplotsConfig {
    fn default() -> Self {
        Self {
            coordinates: crate::argument_layout::ArgumentsMode::Preserve,
            tables: PlotTables::All,
            indent_panels: true,
        }
    }
}

impl BeamerConfig {
    pub(crate) fn indent_for(&self, name: &str) -> bool {
        self.enabled
            && self
                .rules
                .get(name)
                .and_then(|r| r.indent)
                .unwrap_or(self.indent)
    }
    pub(crate) fn breaks_for(&self, name: &str) -> bool {
        self.enabled
            && self
                .rules
                .get(name)
                .and_then(|r| r.breaks)
                .unwrap_or(self.breaks)
    }
    pub(crate) fn alignment_for(&self, name: &str) -> crate::alignment::BeamerLayout {
        if !self.enabled {
            return crate::alignment::BeamerLayout::Preserve;
        }
        self.rules
            .get(name.trim_end_matches('*'))
            .and_then(|r| r.alignment)
            .unwrap_or(self.alignment)
    }
}
impl PlotTables {
    pub(crate) const fn inline(self) -> bool {
        matches!(self, Self::Inline | Self::All)
    }
    pub(crate) const fn named(self) -> bool {
        matches!(self, Self::Named | Self::All)
    }
}
impl Config {
    pub(crate) fn tikz_columns(&self) -> usize {
        self.tikz.columns.unwrap_or(self.layout.columns)
    }
    pub(crate) fn math_columns(&self) -> usize {
        self.math.columns.unwrap_or(self.layout.columns)
    }
    pub(crate) const fn tikz_spacing(&self) -> bool {
        self.tikz.enabled && self.tikz.spacing
    }
    pub(crate) const fn tikz_alignment(&self) -> bool {
        self.tikz.enabled && self.tikz.alignment && self.alignment.enabled
    }
    pub(crate) const fn plot_tables(&self) -> PlotTables {
        if self.tikz_alignment() {
            self.tikz.pgfplots.tables
        } else {
            PlotTables::Preserve
        }
    }
    pub(crate) fn consecutive(&self) -> bool {
        self.alignment.enabled
            && self.alignment.consecutive != crate::alignment::Consecutive::Preserve
    }
    pub(crate) fn align_comments(&self) -> bool {
        self.alignment.enabled && self.comments.alignment != CommentAlignment::Preserve
    }
    pub(crate) const fn align_equals(&self) -> bool {
        self.alignment.enabled && self.alignment.equals
    }
}
