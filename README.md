# <img src="https://raw.githubusercontent.com/PrimeX-06/tift/main/site/branding/tift-logo.svg" alt="" width="40" height="40"> tift — A fast LaTeX and BibTeX formatter

[![GitHub release](https://img.shields.io/github/v/release/PrimeX-06/tift?label=CLI&logo=github)](https://github.com/PrimeX-06/tift/releases/latest)
[![crates.io](https://img.shields.io/crates/v/tift?logo=rust)](https://crates.io/crates/tift)
[![CI](https://img.shields.io/github/actions/workflow/status/PrimeX-06/tift/ci.yml?branch=main&label=CI)](https://github.com/PrimeX-06/tift/actions/workflows/ci.yml)
[![VS Code extension](https://img.shields.io/github/v/release/PrimeX-06/tift-vscode?label=VS%20Code)](https://github.com/PrimeX-06/tift-vscode/releases/latest)
[![Rust 1.99.1+](https://img.shields.io/badge/Rust-1.99.1%2B-orange)](https://www.rust-lang.org/)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

tift keeps the source of a shared paper easy to review. Equations and table columns line up, nested lists show their structure, and bibliography entries follow the same layout. Coauthors can share one `tift.toml` and use it in their editors and in CI.

**[Try the Playground](https://primex-06.github.io/tift/#playground)** — Paste your own LaTeX or BibTeX snippet and see the formatted source as you type.

[Install](#install) · [Quick start](#quick-start) · [Editor](#editor) · [User guide](https://github.com/PrimeX-06/tift/wiki)

![LaTeX before and after formatting, showing environment indentation, math spacing, and alignment of equations and table columns](site/branding/tift-latex-formatting.png)

![BibTeX before and after formatting, showing field indentation and aligned equals signs](site/branding/tift-bibtex-formatting.png)

## Install

[Download the tift 0.6.0 archive for your platform](https://github.com/PrimeX-06/tift/releases/tag/v0.6.0), extract the executable and add its directory to `PATH`.

With Rust 1.99.1 or later, you can also install tift using Cargo.

```sh
cargo install tift --locked --registry crates-io
tift --version
```

See the [installation guide](https://github.com/PrimeX-06/tift/wiki/Getting-Started) for platform setup, updates, and troubleshooting.

## Quick start

Preview the diff for one file. When you're happy with it, apply the changes.

```sh
tift --diff main.tex
tift main.tex
```

Working on an existing paper? Run `tift --diff --changed-since HEAD` to preview formatting on just the lines you edited. To format the whole project, run `tift .` from its root. Use `tift --check .` in CI.

You can also pass a bibliography (`references.bib`) or a BibTeX style file (`journal.bst`) in place of `main.tex`. [Command-line guide](https://github.com/PrimeX-06/tift/wiki/CLI)

## Performance

The [benchmark](https://github.com/PrimeX-06/tift/blob/v0.6.0/performance/authored_works.py) checks 85 files across 18 workloads from 17 pinned repositories. It runs each workload with one worker, includes CLI startup and measures 12 passes after a warm-up. [Results and methodology](https://github.com/PrimeX-06/tift/wiki/Performance)

```sh
python performance/authored_works.py --mode formal --tift path/to/tift
```

## Configuration

tift uses two-space indentation and preserves prose line breaks by default. To enable wrapping at 88 columns, save this as `tift.toml` beside your project's `main.tex`. Wrapping also supports Chinese, Japanese, and Korean text.

```toml
[wrap]
mode = "wrap"
```

Run `tift --check-config main.tex` to validate your settings. If you are upgrading from 0.5, move `wrap.columns` to `layout.columns`. [Migration reference](https://github.com/PrimeX-06/tift/blob/v0.6.0/CHANGELOG.md#breaking-configuration-changes) · [Annotated configuration](https://github.com/PrimeX-06/tift/blob/main/examples/tift.toml)

## Editor

Install the [tift extension](https://marketplace.visualstudio.com/items?itemName=PrimeX-06.tift-vscode), then choose **tift** under **Format Document With… → Configure Default Formatter**. It supports selection formatting and format on save alongside LaTeX Workshop. [Offline VSIX downloads](https://github.com/PrimeX-06/tift-vscode/releases/latest) · [Editor guide](https://github.com/PrimeX-06/tift/wiki/VS-Code)

### Use tift through LaTeX Workshop

If you already use LaTeX Workshop as your LaTeX formatter, install `tift` on your `PATH` and add these settings to `.vscode/settings.json`:

```json
{
    "latex-workshop.formatting.latex": "latexindent",
    "latex-workshop.formatting.latexindent.path": "tift",
    "latex-workshop.formatting.latexindent.args": ["--print", "%TMPFILE%"],
    "[latex]": {
        "editor.defaultFormatter": "James-Yu.latex-workshop"
    }
}
```

Run **Format Document** in a `.tex` file. For format on save, add `"editor.formatOnSave": true` inside `[latex]`. [LaTeX Workshop setup and limitations](https://github.com/PrimeX-06/tift/wiki/VS-Code#latex-workshop-fallback)

## Documentation

| Guide | Contents |
|---|---|
| [Formatting examples](https://github.com/PrimeX-06/tift/wiki/Formatting-Examples) | See how documents, tables, equations, and bibliographies are formatted |
| [Math](https://github.com/PrimeX-06/tift/wiki/Math-Formatting), [tables](https://github.com/PrimeX-06/tift/wiki/Table-Alignment), [bibliographies](https://github.com/PrimeX-06/tift/wiki/BibTeX), and [code](https://github.com/PrimeX-06/tift/wiki/Code-Formatting) | Feature behavior and settings |
| [Configuration](https://github.com/PrimeX-06/tift/wiki/Configuration) | Customize formatting rules |
| [Editor integration](https://github.com/PrimeX-06/tift/wiki/Editor-Integration) | VS Code, Neovim, pre-commit, and CI |
| [Supported syntax](https://github.com/PrimeX-06/tift/wiki/Supported-Syntax) | File types, packages, and formatting controls |

[Ask a question](https://github.com/PrimeX-06/tift/discussions) · [Report an issue](https://github.com/PrimeX-06/tift/issues)

## License

[MIT](LICENSE).
