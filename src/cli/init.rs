use super::{FileKind, config_io, project_context};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;
use toml_edit::{Array, Document};

pub(super) fn run(directory: &Path, no_cache: bool) -> Result<(), String> {
    let started = Instant::now();
    let root = config_io::absolute(
        &fs::canonicalize(directory)
            .map_err(|error| format!("{}: {error}", directory.display()))?,
        Path::new(""),
    );
    if !root.is_dir() {
        return Err(format!(
            "{}: expected a project directory",
            directory.display()
        ));
    }
    let path = root.join("tift.toml");
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    if config_io::personal_config_path(&cwd)
        .is_some_and(|personal| super::same_path(&path, &personal))
    {
        return Err(format!(
            "{} is the global configuration; run tift init in a project directory",
            path.display()
        ));
    }
    let original = match fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let mut loader = config_io::Loader::new(
        original.as_ref().map(|_| path.as_path()),
        original.is_none(),
        toml::Value::Table(toml::Table::new()),
    )?;
    let base = loader.for_path(&root.join("main.tex"))?.config;
    let snapshot = project_context::ProjectSnapshot::new(!no_cache, false, None);
    let mut states = BTreeMap::new();
    let mut figures = Vec::new();
    let specified = base.config.project.mains.as_ref();
    let mains = if let Some(mains) = specified {
        mains.clone()
    } else {
        discover_mains(&root, &mut loader, &snapshot, &mut figures, &mut states)?
    };
    if specified.is_none() && !mains.is_empty() {
        let text = append_mains(original.as_deref().unwrap_or_default(), &mains, &root)?;
        persist(&path, original.as_deref(), &text)?;
    } else if original.is_none() {
        persist(
            &path,
            None,
            "# tift configuration. Unspecified settings use built-in defaults.\n",
        )?;
    }
    report_roots(&mains, &figures, specified.is_some());
    for main in &mains {
        if no_cache {
            eprintln!("{}: cache disabled", main.display());
            continue;
        }
        let state = match states.remove(main) {
            Some(state) => state,
            None => snapshot.inspect_main(main, &loader.for_path(main)?.config)?,
        };
        eprintln!(
            "{}: {} member(s), cache {}",
            main.display(),
            state.members.len(),
            state.cache_status
        );
    }
    eprintln!(
        "{}: {} root(s), {:.3} s",
        path.display(),
        mains.len(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn discover_mains(
    root: &Path,
    loader: &mut config_io::Loader,
    snapshot: &project_context::ProjectSnapshot,
    figures: &mut Vec<PathBuf>,
    states: &mut BTreeMap<PathBuf, project_context::MainInspection>,
) -> Result<Vec<PathBuf>, String> {
    let mut candidates = Vec::new();
    for input in super::collect_files(&[root.to_owned()])? {
        if input.kind != FileKind::Tex {
            continue;
        }
        let options = loader.for_path(&input.path)?;
        if !options.excluded {
            match snapshot
                .document_class(&input.path, &options.config)
                .map_err(|error| format!("{}: {error}", input.path.display()))?
            {
                Some(project_context::DocumentClass::Standalone) => figures.push(input.path),
                Some(project_context::DocumentClass::Other) => candidates.push(input.path),
                None => (),
            }
        }
    }
    if candidates.is_empty() && figures.len() == 1 {
        candidates.append(figures);
    }
    candidates.sort_by_key(|path| (path != &root.join("main.tex"), path.clone()));
    let mut nested = HashSet::new();
    for main in &candidates {
        let options = loader.for_path(main)?.config;
        let state = snapshot.inspect_main(main, &options)?;
        nested.extend(
            candidates
                .iter()
                .filter(|other| *other != main && state.members.contains(*other))
                .cloned(),
        );
        states.insert(main.clone(), state);
    }
    let mains: Vec<_> = candidates
        .iter()
        .filter(|main| !nested.contains(*main))
        .cloned()
        .collect();
    if let Some(unowned) = candidates.iter().find(|candidate| {
        !mains
            .iter()
            .any(|main| states[main].members.contains(*candidate))
    }) {
        return Err(format!(
            "cyclic document roots at {}; set project.mains explicitly",
            unowned.display()
        ));
    }
    Ok(mains)
}

fn report_roots(mains: &[PathBuf], figures: &[PathBuf], specified: bool) {
    if !figures.is_empty() {
        eprintln!(
            "{} standalone document(s) omitted from automatic mains; list any independent figure \
                roots explicitly in project.mains.",
            figures.len()
        );
    }
    if mains.is_empty() && figures.is_empty() {
        eprintln!(
            "No project roots: {}.",
            if specified {
                "project.mains is empty"
            } else {
                "no independent TeX document with a document class found"
            }
        );
    }
}

fn append_mains(source: &str, mains: &[PathBuf], root: &Path) -> Result<String, String> {
    use std::fmt::Write;

    let document = Document::parse(source).map_err(|error| error.to_string())?;
    let mut paths = Array::new();
    for path in mains {
        paths.push(
            path.strip_prefix(root)
                .map_err(|error| error.to_string())?
                .to_str()
                .ok_or("non-Unicode main path")?
                .replace('\\', "/"),
        );
    }
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut text = source.to_owned();
    let assignment = format!("mains = {paths}");
    let table = document.get("project");
    if let Some(inline) = table.and_then(|item| item.as_inline_table()) {
        let start = inline.span().ok_or("missing inline project span")?.start + 1;
        let separator = if inline.is_empty() { "" } else { ", " };
        text.insert_str(start, &format!("{assignment}{separator}"));
    } else if table
        .and_then(|item| item.as_table())
        .is_some_and(toml_edit::Table::is_dotted)
    {
        let start = source
            .strip_prefix('\u{feff}')
            .map_or(0, |_| '\u{feff}'.len_utf8());
        text.insert_str(start, &format!("project.{assignment}{newline}"));
    } else if let Some(header) = table
        .and_then(|item| item.as_table())
        .filter(|table| !table.is_implicit())
        .and_then(toml_edit::Table::span)
    {
        if let Some(end) = source[header.start..].find('\n') {
            text.insert_str(header.start + end + 1, &format!("{assignment}{newline}"));
        } else {
            let _ = write!(text, "{newline}{assignment}{newline}");
        }
    } else {
        if !source.is_empty() && !source.ends_with('\n') {
            text.push_str(newline);
        }
        if !source.is_empty() {
            text.push_str(newline);
        }
        let _ = write!(text, "[project]{newline}{assignment}{newline}");
    }
    let _: toml::Table =
        toml::from_str(&text).map_err(|error| format!("cannot insert project.mains: {error}"))?;
    Ok(text)
}

fn persist(path: &Path, original: Option<&str>, text: &str) -> Result<(), String> {
    use std::io::Write;

    let _lock = super::lock_output(path)?;
    if let Some(original) = original {
        return super::atomic_write(path, original.as_bytes(), text.as_bytes());
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("{}: missing project directory", path.display()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    temp.write_all(text.as_bytes())
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|error| error.to_string())?;
    temp.persist_noclobber(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(())
}
