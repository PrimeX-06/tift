use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::config;
use crate::{CompiledConfig, Config, ConfigError};
use ignore::gitignore::{Gitignore, GitignoreBuilder};

pub fn minimal_toml() -> Result<String, ConfigError> {
    let defaults = Config::default().document()?;
    let mut output =
        String::from("# tift configuration. Unspecified settings use built-in defaults.\n\n");
    for (section, keys) in [
        ("layout", &["columns"][..]),
        ("indent", &["style", "width"]),
        ("wrap", &["mode"]),
        ("whitespace", &["trim-trailing", "max-blank-lines", "pangu"]),
        ("breaks", &["enabled"]),
        ("preamble", &["indent", "groups"]),
        ("alignment", &["enabled", "consecutive"]),
        ("arguments", &["mode"]),
        ("lists", &["labels"]),
        ("comments", &["wrap"]),
        ("math", &["enabled"]),
        ("tikz", &["enabled", "spacing", "alignment"]),
        ("beamer", &["enabled", "alignment"]),
        ("bibtex", &["align-fields"]),
        ("output", &["line-ending", "final-newline"]),
        ("cache", &["enabled"]),
    ] {
        let mut fields = toml::Table::new();
        for &key in keys {
            let default = defaults
                .get(section)
                .and_then(|table| table.get(key))
                .ok_or_else(|| ConfigError(format!("missing default for {section}.{key}")))?;
            fields.insert(key.into(), default.clone());
        }
        let table = toml::Table::from_iter([(section.into(), toml::Value::Table(fields))]);
        output.push_str(&toml::to_string_pretty(&table).map_err(|e| ConfigError(e.to_string()))?);
        output.push('\n');
    }
    Ok(output)
}

struct Document {
    value: toml::Value,
    raw_value: toml::Value,
    exclude_root: PathBuf,
    overrides_root: PathBuf,
    overrides: Vec<Override>,
    sources: Vec<PathBuf>,
}

struct Override {
    matcher: Gitignore,
    value: toml::Value,
}

struct CachedConfig {
    config: Arc<CompiledConfig>,
    excludes: Gitignore,
}

type ConfigCacheKey = (Option<PathBuf>, Vec<usize>, bool, Option<char>);

#[derive(Clone)]
pub struct EffectiveConfig {
    pub config: Arc<CompiledConfig>,
    pub excluded: bool,
    pub sources: Vec<PathBuf>,
    pub matched_overrides: usize,
}

impl EffectiveConfig {
    pub fn warnings(&self) -> Vec<&'static str> {
        use crate::alignment::{BeamerLayout, Consecutive};
        use config::{CommentAlignment, PreambleGroups};

        let config = &self.config.config;
        let mut warnings = Vec::new();
        if !config.tikz.enabled && config.tikz.alignment {
            warnings.push("tikz.alignment is inactive because tikz.enabled is false");
        }
        if !config.beamer.enabled && config.beamer.alignment != BeamerLayout::Preserve {
            warnings.push("beamer.alignment is inactive because beamer.enabled is false");
        }
        if !config.alignment.enabled {
            if config.tikz.enabled && config.tikz.alignment {
                warnings.push("tikz.alignment is inactive because alignment.enabled is false");
            }
            if config.beamer.enabled && config.beamer.alignment != BeamerLayout::Preserve {
                warnings.push("beamer.alignment is inactive because alignment.enabled is false");
            }
            if config.comments.alignment != CommentAlignment::Preserve {
                warnings.push("comments.alignment is inactive because alignment.enabled is false");
            }
            if config.alignment.consecutive != Consecutive::Preserve {
                warnings
                    .push("alignment.consecutive is inactive because alignment.enabled is false");
            }
        }
        if !config.breaks.enabled && config.beamer.enabled && config.beamer.breaks {
            warnings.push("beamer.breaks is inactive because breaks.enabled is false");
        }
        if config.preamble.groups != PreambleGroups::Preserve {
            if !config.breaks.enabled {
                warnings.push("preamble.groups is inactive because breaks.enabled is false");
            } else if config.breaks.categories.contains_key("command") {
                warnings.push("breaks.categories.command overrides preamble.groups");
            }
            if config.whitespace.blank_lines.limit() == Some(0) {
                warnings.push(if config.preamble.groups == PreambleGroups::Separate {
                    "preamble.groups = \"separate\" is inactive because whitespace.max-blank-lines is 0"
                } else {
                    "preamble.groups = \"compact\" uses single line breaks because whitespace.max-blank-lines is 0"
                });
            }
        }
        warnings
    }
}

/// Resolve configs before dispatching files to worker threads. The compiled
/// configurations are shared by all files with the same applicable overrides.
pub struct Loader {
    explicit: Option<PathBuf>,
    no_config: bool,
    cli: toml::Value,
    cwd: PathBuf,
    documents: HashMap<(PathBuf, bool), Arc<Document>>,
    personal_path: Option<PathBuf>,
    warned_projects: HashSet<PathBuf>,
    discovered: HashMap<PathBuf, Option<PathBuf>>,
    compiled: HashMap<ConfigCacheKey, CachedConfig>,
    pgf_chapters: HashMap<PathBuf, HashSet<String>>,
    tkz_chapters: HashMap<PathBuf, HashSet<String>>,
    matching_parents: HashMap<PathBuf, Option<PathBuf>>,
    global: std::cell::OnceCell<Option<PathBuf>>,
}

// The distributed chapters have no root directive. Check their include and
// the manual's macro loader before applying its active punctuation grammar.
fn pgf_manual_chapters(directory: &Path) -> HashSet<String> {
    if !fs::read_to_string(directory.join("pgfmanual-en-main-preamble.tex")).is_ok_and(|source| {
        source
            .lines()
            .any(|line| line.trim() == r"\input{pgfmanual-en-macros}")
    }) {
        return HashSet::new();
    }
    let mut pending = vec!["pgfmanual-en-main".to_owned()];
    let mut visited = HashSet::new();
    while let Some(chapter) = pending.pop() {
        if !visited.insert(chapter.clone()) {
            continue;
        }
        if let Ok(text) = fs::read_to_string(directory.join(format!("{chapter}.tex"))) {
            for line in text.lines().map(str::trim) {
                if let Some(child) = line
                    .strip_prefix(r"\input{")
                    .or_else(|| line.strip_prefix(r"\include{"))
                    .and_then(|value| value.strip_suffix('}'))
                {
                    let child = child.strip_suffix(".tex").unwrap_or(child);
                    if child.starts_with("pgfmanual-en-")
                        && child
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    {
                        pending.push(child.to_owned());
                    }
                }
            }
        }
    }
    visited
}

impl Loader {
    pub fn new(explicit: Option<&Path>, no_config: bool, cli: toml::Value) -> Result<Self, String> {
        let cwd =
            std::env::current_dir().map_err(|e| format!("cannot read current directory: {e}"))?;
        let explicit = explicit
            .map(|path| {
                fs::canonicalize(path)
                    .map(|path| absolute(&path, &cwd))
                    .map_err(|e| format!("{}: {e}", path.display()))
            })
            .transpose()?;
        let mut loader = Self {
            explicit,
            no_config,
            cli,
            personal_path: (!no_config).then(|| personal_config_path(&cwd)).flatten(),
            warned_projects: HashSet::new(),
            cwd,
            documents: HashMap::new(),
            discovered: HashMap::new(),
            compiled: HashMap::new(),
            pgf_chapters: HashMap::new(),
            tkz_chapters: HashMap::new(),
            matching_parents: HashMap::new(),
            global: std::cell::OnceCell::new(),
        };
        if let Some(path) = loader.explicit.clone() {
            loader.load(&path)?;
        }
        Ok(loader)
    }

    pub fn for_path(&mut self, path: &Path) -> Result<EffectiveConfig, String> {
        let absolute = absolute(path, &self.cwd);
        let source = self.configuration_source(&absolute)?;
        let document = match &source {
            Some(path) => Some(self.load(path)?),
            None => None,
        };
        let matched: Vec<usize> = document
            .as_ref()
            .map(|doc| {
                doc.overrides
                    .iter()
                    .enumerate()
                    .filter_map(|(index, rule)| {
                        matches_path(&rule.matcher, &absolute, &mut self.matching_parents)
                            .then_some(index)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let pgf_manual = absolute.extension().is_some_and(|ext| ext == "tex")
            && absolute
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| {
                    stem.starts_with("pgfmanual-en-")
                        && absolute.parent().is_some_and(|directory| {
                            self.pgf_chapters
                                .entry(directory.to_owned())
                                .or_insert_with(|| pgf_manual_chapters(directory))
                                .contains(stem)
                        })
                });
        let entry_short_verb = self.entry_short_verb(&absolute);
        let key = (
            source.clone(),
            matched.clone(),
            pgf_manual,
            entry_short_verb,
        );
        let matched_overrides = matched.len();
        if let Some(cached) = self.compiled.get(&key) {
            return Ok(EffectiveConfig {
                config: Arc::clone(&cached.config),
                excluded: matches_path(&cached.excludes, &absolute, &mut self.matching_parents),
                sources: document
                    .as_ref()
                    .map_or_else(Vec::new, |doc| doc.sources.clone()),
                matched_overrides,
            });
        }
        {
            let mut value = document.as_ref().map_or_else(
                || toml::Value::Table(toml::Table::new()),
                |doc| doc.value.clone(),
            );
            if let Some(doc) = &document {
                for index in matched {
                    config::merge_values(&mut value, doc.overrides[index].value.clone());
                }
            }
            config::merge_values(&mut value, self.cli.clone());
            normalize_cache_directory(
                value.as_table_mut().ok_or_else(|| {
                    config_error(source.as_deref(), "expected configuration table")
                })?,
                &self.cwd,
                source.as_deref(),
            )?;
            let mut config =
                Config::from_value(value).map_err(|e| config_error(source.as_deref(), e))?;
            config.syntax.entry_short_verbs.extend(entry_short_verb);
            if pgf_manual {
                config
                    .syntax
                    .package_load_events
                    .push(config::PackageLoadEvent {
                        at: 0,
                        loader: None,
                        packages: [("pgfmanual-en-macros".to_owned(), true)].into(),
                    });
            }
            let root = document
                .as_ref()
                .map_or(self.cwd.as_path(), |doc| doc.exclude_root.as_path());
            let excludes = matcher(root, &config.files.exclude)
                .map_err(|e| config_error(source.as_deref(), e))?;
            let config = Arc::new(
                CompiledConfig::try_new(config).map_err(|e| config_error(source.as_deref(), e))?,
            );
            let effective = EffectiveConfig {
                config: Arc::clone(&config),
                excluded: matches_path(&excludes, &absolute, &mut self.matching_parents),
                sources: document
                    .as_ref()
                    .map_or_else(Vec::new, |doc| doc.sources.clone()),
                matched_overrides,
            };
            self.compiled.insert(key, CachedConfig { config, excludes });
            Ok(effective)
        }
    }

    fn configuration_source(&mut self, path: &Path) -> Result<Option<PathBuf>, String> {
        if self.no_config {
            return Ok(None);
        }
        if self.explicit.is_some() {
            return Ok(self.explicit.clone());
        }
        let directory = path.parent().unwrap_or(&self.cwd).to_path_buf();
        if let Some(path) = self.discover(&directory)? {
            return Ok(Some(path));
        }
        if let Some(cached) = self.global.get() {
            return Ok(cached.clone());
        }
        let found = discover_global(self.personal_path.as_deref(), &self.cwd)?;
        Ok(self.global.get_or_init(|| found).clone())
    }

    fn entry_short_verb(&mut self, path: &Path) -> Option<char> {
        use crate::packages::listing_wrappers;

        listing_wrappers::tkz_manual_main(path)
            .and_then(|main| {
                let chapters = self.tkz_chapters.entry(main.clone()).or_insert_with(|| {
                    fs::read_to_string(main).map_or_else(
                        |_| HashSet::new(),
                        |text| listing_wrappers::tkz_short_verb_chapters(&text),
                    )
                });
                chapters
                    .contains(path.file_stem()?.to_str()?)
                    .then_some('|')
            })
            .or_else(|| listing_wrappers::easyfloats_chapter_backtick(path))
    }

    fn discover(&mut self, start: &Path) -> Result<Option<PathBuf>, String> {
        if let Some(found) = self.discovered.get(start) {
            return Ok(found.clone());
        }
        let mut directory = start.to_path_buf();
        let mut visited = Vec::new();
        let found = loop {
            if let Some(found) = self.discovered.get(&directory) {
                break found.clone();
            }
            visited.push(directory.clone());
            let candidate = directory.join("tift.toml");
            match fs::metadata(&candidate) {
                Ok(meta) if meta.is_file() => {
                    break Some(
                        fs::canonicalize(&candidate)
                            .map(|path| absolute(&path, &self.cwd))
                            .map_err(|e| format!("{}: {e}", candidate.display()))?,
                    );
                }
                Ok(_) => {
                    return Err(format!(
                        "{}: configuration must be a file",
                        candidate.display()
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", candidate.display())),
            }
            if directory.join(".git").exists() || !directory.pop() {
                break None;
            }
        };
        for directory in visited {
            self.discovered.insert(directory, found.clone());
        }
        Ok(found)
    }

    fn load(&mut self, path: &Path) -> Result<Arc<Document>, String> {
        let mut pending: Vec<((PathBuf, bool), toml::Value)> = Vec::new();
        let mut seen = HashSet::new();
        let mut current = path.to_path_buf();
        let mut personal = false;
        let mut inherited = loop {
            personal |= self
                .personal_path
                .as_ref()
                .is_some_and(|path| crate::cli::same_path(path, &current));
            let key = (current.clone(), personal);
            if let Some(document) = self.documents.get(&key) {
                break Some(Arc::clone(document));
            }
            if !seen.insert(current.clone()) {
                let chain = pending
                    .iter()
                    .map(|((path, _), _)| path.display().to_string())
                    .chain(std::iter::once(current.display().to_string()))
                    .collect::<Vec<_>>()
                    .join(" -> ");
                return Err(format!("configuration extend cycle: {chain}"));
            }
            let (local, parent) = self.read_document(&current, personal)?;
            pending.push((key, local));
            let Some(parent) = parent else {
                break None;
            };
            current = parent;
        };
        for (key, local) in pending.into_iter().rev() {
            let document = self.compile_document(&key.0, local, inherited.as_deref())?;
            self.documents.insert(key, Arc::clone(&document));
            inherited = Some(document);
        }
        inherited.ok_or_else(|| config_error(Some(path), "empty configuration chain"))
    }

    fn read_document(
        &mut self,
        path: &Path,
        personal: bool,
    ) -> Result<(toml::Value, Option<PathBuf>), String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut local: toml::Value =
            toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let table = local
            .as_table_mut()
            .ok_or_else(|| config_error(Some(path), "expected a TOML table"))?;
        let extend = table
            .remove("extend")
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| config_error(Some(path), "extend must be a path string"))
            })
            .transpose()?;
        let root = path.parent().unwrap_or(&self.cwd).to_path_buf();
        if personal
            && table.remove("project").is_some()
            && self.warned_projects.insert(path.to_owned())
        {
            eprintln!(
                "warning: {}: ignoring experimental [project] settings in global configuration; \
                    put them in the project's tift.toml",
                path.display()
            );
        }
        normalize_cache_directory(table, &root, Some(path))?;
        normalize_project(table, &root).map_err(|error| config_error(Some(path), error))?;
        let parent = extend
            .map(|extend| {
                fs::canonicalize(root.join(&extend))
                    .map(|path| absolute(&path, &self.cwd))
                    .map_err(|e| config_error(Some(path), format!("cannot extend {extend:?}: {e}")))
            })
            .transpose()?;
        Ok((local, parent))
    }

    fn compile_document(
        &self,
        path: &Path,
        local: toml::Value,
        inherited: Option<&Document>,
    ) -> Result<Arc<Document>, String> {
        let root = path.parent().unwrap_or(&self.cwd);
        let local_excludes = local
            .get("files")
            .and_then(toml::Value::as_table)
            .is_some_and(|files| files.contains_key("exclude"));
        let local_overrides = local.get("overrides").is_some();
        let exclude_root = inherited
            .filter(|_| !local_excludes)
            .map_or(root, |doc| &doc.exclude_root);
        let overrides_root = inherited
            .filter(|_| !local_overrides)
            .map_or(root, |doc| &doc.overrides_root);
        let mut value = inherited.map_or_else(
            || toml::Value::Table(toml::Table::new()),
            |doc| doc.raw_value.clone(),
        );
        config::merge_values(&mut value, local);
        let raw_value = value.clone();
        let raw_overrides = value
            .as_table_mut()
            .ok_or_else(|| config_error(Some(path), "expected configuration table"))?
            .remove("overrides");
        let overrides = self.compile_overrides(path, overrides_root, &value, raw_overrides)?;
        Config::from_value(value.clone()).map_err(|e| config_error(Some(path), e))?;
        let mut sources = inherited.map_or_else(Vec::new, |doc| doc.sources.clone());
        sources.push(path.to_path_buf());
        Ok(Arc::new(Document {
            value,
            raw_value,
            exclude_root: exclude_root.to_owned(),
            overrides_root: overrides_root.to_owned(),
            overrides,
            sources,
        }))
    }

    fn compile_overrides(
        &self,
        path: &Path,
        overrides_root: &Path,
        value: &toml::Value,
        raw_overrides: Option<toml::Value>,
    ) -> Result<Vec<Override>, String> {
        let mut overrides = Vec::new();
        if let Some(raw) = raw_overrides {
            let toml::Value::Array(array) = raw else {
                return Err(config_error(
                    Some(path),
                    "overrides must be an array of tables",
                ));
            };
            for (index, rule_value) in array.into_iter().enumerate() {
                let toml::Value::Table(mut table) = rule_value else {
                    return Err(config_error(
                        Some(path),
                        format!("overrides[{index}] must be a table"),
                    ));
                };
                let Some(toml::Value::Array(patterns)) = table.remove("files") else {
                    return Err(config_error(
                        Some(path),
                        format!("overrides[{index}].files must be an array of patterns"),
                    ));
                };
                if patterns.is_empty() {
                    return Err(config_error(
                        Some(path),
                        format!("overrides[{index}].files must not be empty"),
                    ));
                }
                let patterns = patterns
                    .iter()
                    .map(|value| {
                        value
                            .as_str()
                            .filter(|value| !value.is_empty())
                            .map(str::to_owned)
                            .ok_or_else(|| {
                                config_error(
                                    Some(path),
                                    format!(
                                        "overrides[{index}].files must contain nonempty strings"
                                    ),
                                )
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                if table.contains_key("extend") || table.contains_key("overrides") {
                    return Err(config_error(
                        Some(path),
                        format!(
                            "overrides[{index}] cannot extend configs or define nested overrides"
                        ),
                    ));
                }
                if table.contains_key("project") {
                    return Err(config_error(
                        Some(path),
                        format!("overrides[{index}] cannot define project settings"),
                    ));
                }
                normalize_cache_directory(&mut table, overrides_root, Some(path))?;
                let overlay = toml::Value::Table(table);
                // Validate every override, including ones that do not match the
                // current file, with the inherited base as its starting point.
                let mut validation = value.clone();
                config::merge_values(&mut validation, overlay.clone());
                config::merge_values(&mut validation, self.cli.clone());
                let validation = Config::from_value(validation)
                    .map_err(|e| config_error(Some(path), format!("overrides[{index}]: {e}")))?;
                CompiledConfig::try_new(validation)
                    .map_err(|e| config_error(Some(path), format!("overrides[{index}]: {e}")))?;
                overrides.push(Override {
                    matcher: matcher(overrides_root, &patterns)
                        .map_err(|e| config_error(Some(path), e))?,
                    value: overlay,
                });
            }
        }
        Ok(overrides)
    }
}

fn normalize_project(table: &mut toml::Table, root: &Path) -> Result<(), String> {
    let Some(value) = table.get_mut("project") else {
        return Ok(());
    };
    let mut project: crate::config::ProjectConfig = value
        .clone()
        .try_into()
        .map_err(|error| format!("project: {error}"))?;
    if let Some(mains) = &mut project.mains {
        let mut seen = HashSet::new();
        for main in mains.iter_mut() {
            let file = fs::canonicalize(root.join(&main))
                .map_err(|error| format!("project.mains: {}: {error}", main.display()))?;
            if !file.is_file() || crate::FileKind::from_path(&file) != Some(crate::FileKind::Tex) {
                return Err(format!(
                    "project.mains: expected a TeX document: {}",
                    main.display()
                ));
            }
            *main = absolute(&file, root);
        }
        mains.retain(|main| seen.insert(main.clone()));
    }
    for label in project.encoding.iter().chain(project.encodings.values()) {
        super::source_encoding::SourceFile::validate_label(label)
            .map_err(|error| format!("project encoding {label:?}: {error}"))?;
    }
    for (key, label) in std::mem::take(&mut project.encodings) {
        if key.is_empty() {
            return Err("project.encodings: empty path".into());
        }
        let path = root.join(&key);
        let mut normalized = absolute(&fs::canonicalize(&path).unwrap_or(path), root)
            .to_string_lossy()
            .replace('\\', "/");
        if key.ends_with('/') && !normalized.ends_with('/') {
            normalized.push('/');
        }
        if project.encodings.insert(normalized, label).is_some() {
            return Err(format!("project.encodings: duplicate path {key:?}"));
        }
    }
    let mut normalized = toml::Value::try_from(project).map_err(|error| error.to_string())?;
    if let Some(fields) = normalized.as_table_mut() {
        fields.retain(|key, _| value.get(key).is_some());
    }
    *value = normalized;
    Ok(())
}

fn normalize_cache_directory(
    table: &mut toml::Table,
    root: &Path,
    source: Option<&Path>,
) -> Result<(), String> {
    let Some(value) = table
        .get_mut("cache")
        .and_then(toml::Value::as_table_mut)
        .and_then(|cache| cache.get_mut("directory"))
    else {
        return Ok(());
    };
    let Some(directory) = value.as_str() else {
        return Err(config_error(
            source,
            "cache.directory must be a path string",
        ));
    };
    if directory.is_empty() {
        return Err(config_error(source, "cache.directory must not be empty"));
    }
    *value = toml::Value::String(
        absolute(Path::new(directory), root)
            .to_string_lossy()
            .into_owned(),
    );
    Ok(())
}

/// Personal defaults are a fallback when no project configuration is found.
/// An explicit directory also makes discovery reproducible in editors and CI.
pub fn personal_config_path(cwd: &Path) -> Option<PathBuf> {
    let directory = if let Some(directory) = std::env::var_os("TIFT_CONFIG_HOME") {
        if directory.is_empty() {
            return None;
        }
        Some(PathBuf::from(directory))
    } else {
        platform_config_directory()
    };
    let candidate = absolute(&directory?.join("tift.toml"), cwd);
    Some(fs::canonicalize(&candidate).map_or_else(
        |_| {
            candidate
                .parent()
                .and_then(|dir| fs::canonicalize(dir).ok())
                .map(|dir| absolute(&dir, cwd).join("tift.toml"))
                .unwrap_or(candidate)
        },
        |path| absolute(&path, cwd),
    ))
}

fn discover_global(candidate: Option<&Path>, cwd: &Path) -> Result<Option<PathBuf>, String> {
    let Some(candidate) = candidate else {
        return Ok(None);
    };
    match fs::metadata(candidate) {
        Ok(meta) if meta.is_file() => fs::canonicalize(candidate)
            .map(|path| Some(absolute(&path, cwd)))
            .map_err(|error| format!("{}: {error}", candidate.display())),
        Ok(_) => Err(format!(
            "{}: global configuration must be a file",
            candidate.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", candidate.display())),
    }
}

fn platform_config_directory() -> Option<PathBuf> {
    let variable = |name| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    {
        variable("APPDATA")
            .or_else(|| variable("USERPROFILE").map(|home| home.join("AppData/Roaming")))
            .map(|directory| directory.join("tift"))
    }
    #[cfg(not(windows))]
    {
        if let Some(directory) = variable("XDG_CONFIG_HOME") {
            return Some(directory.join("tift"));
        }
        #[cfg(target_os = "macos")]
        let suffix = "Library/Application Support/tift";
        #[cfg(not(target_os = "macos"))]
        let suffix = ".config/tift";
        variable("HOME").map(|home| home.join(suffix))
    }
}

fn config_error(path: Option<&Path>, error: impl std::fmt::Display) -> String {
    path.map_or_else(
        || format!("configuration: {error}"),
        |path| format!("{}: {error}", path.display()),
    )
}

fn matcher(root: &Path, patterns: &[String]) -> Result<Gitignore, String> {
    let mut builder = GitignoreBuilder::new(root);
    for pattern in patterns {
        builder
            .add_line(None, pattern)
            .map_err(|e| format!("invalid file pattern {pattern:?}: {e}"))?;
    }
    builder.build().map_err(|e| e.to_string())
}

fn matches_path(
    matcher: &Gitignore,
    path: &Path,
    parents: &mut HashMap<PathBuf, Option<PathBuf>>,
) -> bool {
    // Explicit configurations may live outside the input directory. Patterns
    // only address descendants of their declaring configuration's directory.
    if let Ok(relative) = path.strip_prefix(matcher.path()) {
        return matcher
            .matched_path_or_any_parents(relative, false)
            .is_ignore();
    }
    let (Some(parent), Some(filename)) = (path.parent(), path.file_name()) else {
        return false;
    };
    // Directory aliases must share the configuration's canonical root, while
    // a symlinked file keeps its input name for relative pattern matching.
    let canonical = parents.entry(parent.to_path_buf()).or_insert_with(|| {
        fs::canonicalize(parent)
            .ok()
            .map(|canonical| absolute(&canonical, parent))
    });
    canonical.as_ref().is_some_and(|parent| {
        parent
            .join(filename)
            .strip_prefix(matcher.path())
            .is_ok_and(|relative| {
                matcher
                    .matched_path_or_any_parents(relative, false)
                    .is_ignore()
            })
    })
}

pub fn absolute(path: &Path, cwd: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut result = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            #[cfg(windows)]
            Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::VerbatimDisk(letter) => {
                    result.push(format!("{}:", char::from(letter)));
                }
                std::path::Prefix::VerbatimUNC(server, share) => {
                    let mut unc = std::ffi::OsString::from("\\\\");
                    unc.push(server);
                    unc.push("\\");
                    unc.push(share);
                    result.push(unc);
                }
                _ => result.push(component.as_os_str()),
            },
            _ => result.push(component.as_os_str()),
        }
    }
    result
}
