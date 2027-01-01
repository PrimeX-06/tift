# Changelog

## 0.6.0

### Project parsing and file handling

- **TeX engines** — Interpret `^^` sequences according to `project.engine`. The default `"auto"` reads the root document's `% !TeX program` comment and falls back to `"common"`. An explicit `"pdftex"`, `"xetex"`, `"luatex"` or `"common"` setting takes precedence.
- **Multi-file documents** — Follow `\InputIfFileExists`, track category codes and verbatim delimiters across files, and reuse analysis of unchanged project sections after edits. Choose the input branch according to file availability. Preserve nested ConTeXt MetaPost blocks.
- **Diagnostics** — Preserve invalid UTF-8 bytes confined to TeX comments and report their count and first location. Recognize `inputenc` after common Beamer theme settings and flag unsupported standalone carriage returns.
- **File writes** — Remove newly created output locks after writes and project initialization. Wait up to 30 seconds for occupied locks. On Windows, retry temporary sharing failures and recheck the source before replacing it in place.

### Formatting changes

- **Wide tables** — Set `alignment.wrap-rows = "auto"` to reduce excess padding before wrapping complete cells at `layout.columns` (default 88). The default `"off"` and the one-cell-per-line mode `"cells"` also accept `false` and `true` respectively.
- **Math** — Keep compound relations such as `<=` and `:=` together. Prefer breaks at explicit spacing runs totaling at least 9 mu. Align equation annotations and numeric matrix columns, respecting explicit column specifications.
- **TikZ and PGFPlots** — Align matching path fields, style keys and adjacent `\addplot` table sources. Normalize spacing in coordinates and `\foreach` lists, keep `-- node` together and recheck path breaks after formatting inline math.
- **Beamer and lists** — Align overlays, notes, transitions, item labels and fills. Improve indentation inside columns and line breaks around `\pause` and `\onslide`.
- **Declarations and comments** — Optionally group preamble declarations, align consecutive commands and place trailing comments at a fixed column. Wrap long `\adjustbox` and `\babelprovide` options and format `\SetProtrusion` and `\DeclareQuoteStyle` at the configured width. Indent continued arguments in macro definitions and `\multirow` cells.

### Breaking configuration changes

- Migrate retired keys in project files, `extend` chains, `[[overrides]]` and named rules using the reference below. Use `tift --check-config [file]` to diagnose inactive settings, `--show-config [file]` to inspect effective values or `--dump-config minimal` for a starter file.
- **Rust API** — Update configuration structs to use `config.layout.columns`, `alignment::WrapRows` and `Vec<WrapList>`. Replace `compiled.with_declaration_config(config)` with `CompiledConfig::try_new(config)`. Upgrade `toml` to 1.2 when sharing TOML values.
- **VS Code** — Rename `tift.format.wrapColumns` to `tift.format.layoutColumns` and `tift.format.alignTables` to `tift.format.alignmentEnabled` in user and workspace settings.

<details>
<summary>Configuration migration reference</summary>

#### Layout and whitespace

| Previous key | New setting and default |
|---|---|
| `wrap.columns` | `layout.columns = 88`; optional `math.columns`, `tikz.columns` and `bibtex.columns` inherit it; `--wrap-width` sets it |
| `indent.preamble` | `preamble.indent = false` |
| `breaks.preamble-groups` | `preamble.groups = "preserve"`; use `"separate"` for true, or `"compact"` to also remove blank lines within declaration groups |
| `wrap.description-mode`, `wrap.item-label-mode` | `lists.labels = "inline"`; copy `"inline"`, `"auto"` or `"hanging"`; override one environment with `lists.rules.<env>.labels` |
| `wrap.paragraph-mode` | `wrap.paragraph-headings = "inline"` |
| `wrap.collapse-spaces` | `whitespace.collapse-spaces = true` |
| `whitespace.blank-lines` | `whitespace.max-blank-lines = 2`; use `0` to remove blank lines or `"unlimited"` to keep them |
| `whitespace.remove-trailing` | `whitespace.trim-trailing = true` |
| `whitespace.before-processing` | `whitespace.cleanup-stage = "after"`; use `"both"` for true |
| `whitespace.index-page-spacing` | `whitespace.index-pages = false` |
| `comments.align-trailing` | `comments.alignment = "preserve"`; use `"group"` for true; `"column"` targets `comments.column = 60` with at least `comments.minimum-gap = 2` spaces |

#### TeX alignment

`alignment.enabled = true` now controls all TeX column alignment, including tables, matrices, equation annotations, fills, assignments, consecutive commands, list labels, trailing comments, TikZ, PGFPlots and Beamer. Disabling it overrides local rules. `math.enabled` controls formula formatting separately.

| Previous key | New setting and default |
|---|---|
| `alignment.width` | `alignment.width-mode = "display"`; use `"display"` or `"graphemes"` |
| `alignment.align-by-section` | `alignment.by-section = false` |
| `alignment.align-decimals` | `alignment.numbers = "all"`; use `"preserve"` for false, `"tables"` for S/D columns or `"matrices"` for inferred numeric columns |
| `alignment.align-row-terminators`, `alignment.align-last-row-terminator`, `alignment.align-content-after-row-break` | `alignment.row-terminators = "all"`; choose `"with-content"`, `"preserve"`, `"except-last"` or `"all"` |
| `alignment.fill-fields` | `alignment.fills = true`; `alignment.fill-commands` defaults to `["hfill", "hfil", "dotfill", "hrulefill"]` |
| `arguments.align-equals` | `alignment.equals = true`; keep local `arguments.rules.<command>.align-equals` and `arguments.split-equals` |
| `arguments.align-consecutive` | `alignment.consecutive = "preserve"`; use `"all"` for true, or `"same-command"` / `"declarations"` to restrict |
| `alignment.align-equation-labels` | `math.alignment.labels = true` |
| `alignment.align-math-conditions` | `math.alignment.conditions = true`; `math.alignment.condition-separators` defaults to `["quad", "qquad"]` |

Inside `[alignment.rules.<env>]`, use `width-mode`, `by-section`, `numbers` and `row-terminators`, and rename `align-equation-labels`, `align-math-conditions` and `tikzcd-arrows` to `labels`, `conditions` and `diagram-arrows`. `alignment.declaration-groups` defaults to all six groups and accepts a subset of `macros`, `theorems`, `lengths`, `counters`, `dimensions` and `metadata`.

#### TikZ, PGFPlots and Beamer

| Previous key | New setting and default |
|---|---|
| `whitespace.tikz` | `tikz.spacing = true` and `tikz.alignment = true`; set both to false to disable both |
| `breaks.tikz-paths` | `tikz.paths = "preserve"`; use `"auto"` for true |
| `arguments.foreach-lists` | `tikz.foreach-lists = "preserve"` |
| `alignment.tikzcd-arrows` | `tikz.diagram-arrows = "expand"`; use `"preserve"` for false |
| `breaks.pgfplots-coordinates` | `tikz.pgfplots.coordinates = "preserve"`; use `"expand"` for true |
| `breaks.pgfplots-tables`, `breaks.pgfplots-named-tables` | `tikz.pgfplots.tables = "all"`; use `"all"`, `"inline"`, `"named"` or `"preserve"` |
| `indent.pgfplots-panels` | `tikz.pgfplots.indent-panels = true` |
| `alignment.beamer` | `beamer.alignment = "compact"`; use `"compact"`, `"columns"` or `"preserve"` |
| `indent.beamer-columns`, `indent.beamer-overprint`, `indent.beamer-onslide` | `beamer.indent = true`; set exceptions in `beamer.rules.<kind>.indent` |

Paths, loop lists, diagram arrows and coordinates accept `"preserve"`, `"auto"` and `"expand"`. `tikz.enabled` and `beamer.enabled` control their package formatting; TikZ column alignment also requires `alignment.enabled`, and PGFPlots table alignment is independent of `breaks.enabled`.

#### Code and BibTeX

| Previous key(s) | New setting and default |
|---|---|
| `protect.macro-bodies`, `protect.format-macro-bodies` | `code.macro-bodies = "safe"`; use `"safe"` when both were on, `"preserve"` for protection alone or `"normal"` for ordinary TeX formatting |
| `protect.expl3`, boolean `code.expl3` | `code.expl3 = "format"`; use `"format"` when both were on, `"preserve"` for protection alone or `"normal"` for ordinary TeX processing |
| `bibtex.wrap-name-lists`, `bibtex.wrap-keyword-lists`, `bibtex.wrap-related-lists` | `bibtex.wrap-lists = []`; include `"names"`, `"keywords"` and `"related"` for the enabled switches; `bibtex.wrap-values = false` controls ordinary values separately |

Where a dedicated formatter was enabled with protection off, choose `"safe"` or `"format"` to retain it, or `"normal"` for the general TeX rules.

</details>

## 0.5.0

- **Breaking changes:** remove support for `tex-fmt:` directives in TeX and BibTeX. Add `body_style` to Rust's `CodeConfig`, `tikz` to `WhitespaceConfig`, and `fitchproof` to `IndentConfig`.
- Expand LaTeX3 parsing and formatting for user-defined commands, xparse signatures, variants, nested conditionals, loops, callbacks, and structured code bodies. Add `code.body-style` for LaTeX3 and algorithm2e.
- Improve mathematical layout with nesting-aware line breaks, operator priorities, aligned formulas, mathtools constructs, and equation alignment inside `\Aboxed`.
- Expand package-aware layout for tables, proofs, pseudocode, diagrams, lists, and graphics, including longtable, tabularray, nicematrix, struktex, Fitch proofs, PGFPlots, and TikZ.
- Enable `whitespace.tikz` by default. Normalize TikZ and PGF expression spacing, align path elements, and wrap long paths and option lists.
- Improve project updates and source analysis by reusing syntax trees and source models, reducing repeated scans, and handling incomplete declarations and constructed commands more safely.
- Expose TeX and LaTeX syntax trees and macro forwarding in the Rust API.

## 0.4.0

- **Breaking configuration and Rust API changes:** rename `alignment.align-row-breaks` / `alignment.align-last-row-break` to `alignment.align-row-terminators` / `alignment.align-last-row-terminator` (and the corresponding Rust fields); remove `bibtex.cleanup.enabled`; replace string policy fields with `ArgumentsMode`, `WrapMode`, `LongWordsMode`, `NameCase`, and `ValueDelimiters`.
- Each selected BibTeX cleanup operation now activates independently, without a master switch.
- Expand package-aware layout for tcolorbox and minted options, PGFPlots error bars, algorithm2e blocks, titlesec spacing, table boundaries, TikZ commands, and description labels.
- Wrap listing captions, selected package text arguments, and list-item text while preserving literal arguments and document structure.
- Apply comment wrapping independently of prose `wrap.mode`, including to trailing comments.
- Document the existing `stable` prose wrapping mode in the Rust API; keep example file exclusions opt-in.

## 0.3.1

- Expand safe option and content layouts for tcolorbox, minted, newfloat, caption, todonotes, array, csvsimple, ExPex and nicematrix; split static etoolbox boolean expressions and PGFPlots error-bar options.
- Enable separate lines for multiple outgoing tikz-cd arrows by default; set `alignment.tikzcd-arrows = false` to preserve attached arrows.
- Add package-aware layout for ctable bodies, tkz-euclide drawing statements and aligned-overset expressions. Preserve CSV bindings and delayed row code.
- Improve CJK wrapping and Pangu spacing around text commands and inline math. Handle Unicode grapheme clusters and add `--pangu-only` for spacing a single stdin TeX document while preserving its layout.
- Share command metadata and package-call checks across formatting rules, and reduce repeated allocation in configuration and bibliography processing.

## 0.3.0

- **Breaking Rust API:** replace `format` / `format_ranges` and their variants with `format_input` / `format_selection`, using `DocumentInput`, `TraceLevel` and a returned `FormatReport`. Read text from `report.output.text`; `ranges::try_format_ranges` becomes `ranges::format_local_selection`.
- Extend alignment and line breaking for exam choices, acronyms, listing options, PDF lists, proof trees, bibliography filters, Beamer overlays and supported package records.
- Wrap more revision, note, annotation and parallel-text commands. Improve PGFPlots legend indentation, grammar alternatives and algorithm comment alignment.
- Fix math operator breaks, empty table-cell spacing and inline box spacing. Improve expl3 argument recognition and report mismatched environment endings inside conditional branches.

## 0.2.9

- Breaking configuration cleanup: replace `bibtex.format-filecontents` with `embedded.filecontents`, rename argument-rule `argument` to `mandatory-argument`, and use `wrap.description-mode` / `wrap.paragraph-mode` for label layout. Old keys and aliases are rejected.
- Collapse repeated prose spaces by default (`wrap.collapse-spaces = true`); set it to `false` to preserve them. Command rules inherit built-in argument selection when neither selector is specified; `arguments.graphics-paths = "auto"` expands only multiline or over-width path lists.
- Add consecutive alignment for xcolor palettes, siunitx units, multicol lengths and simple cleveref names; align inline CSV tables when `col sep=comma,trim cells=true` is explicit.
- Expand safe layout for declarations and lists, including outlines, reledmac, biblatex, fontspec, acro, LNCS institutes, Beamer notes and epigraph attributions. Wrap amsmath substacks, aligned cells, inter-equation prose, glossary descriptions, href text and simple blockquotes without altering data arguments.
- Improve table and diagram layout for full-width multicolumn rows, PGF key namespaces, easylist, TikZ graphs, relative CircuitikZ chains, static forest options and simple chemfig chains. Dynamic diagram syntax remains unchanged.
- Carry validated algpseudocode indentation across stored segments, indent standalone onslide declarations in plain Beamer frames, and split paired parallel text commands onto separate lines.

## 0.2.8

- Apply strict Clippy fixes and stabilize the 0.2.7 formatter improvements without changing the documented feature set.
- Set `wrap.strategy = "balanced"` for paragraph-wide wrapping. Default wrapping fills lines more evenly and respects multilingual word boundaries, punctuation and initials.
- Long display formulas can break inside parentheses or before `/`. Starred mathtools matrices honor column alignment, and selected table rows use only their own column widths.
- Improve alignment in tabbing, bytefield and gb4e glosses, and indentation in proofs, index entries and chemfig branches. Preserve ASCII diagrams in comments.
- Add optional spacing rules for prose punctuation, mixed Chinese and ASCII text, and index page lists. BibTeX can normalize page ranges, split Chinese names and sort authors by pinyin.

## 0.2.7

- Forest and qtree split branches by default. Replace `trees.mode = "auto"` or `"preserve"` with `"branches"`. To preserve existing layout, set `trees.forest` or `trees.qtree` to `false`.
- Set `wrap.strategy = "balanced"` for paragraph-wide wrapping. Default wrapping fills lines more evenly and respects multilingual word boundaries, punctuation and initials.
- Long display formulas can break inside parentheses or before `/`. Starred mathtools matrices honor column alignment, and selected table rows use only their own column widths.
- Improve alignment in tabbing, bytefield and gb4e glosses, and indentation in proofs, index entries and chemfig branches. Preserve ASCII diagrams in comments.
- Add optional spacing rules for prose punctuation, mixed Chinese and ASCII text, and index page lists. BibTeX can normalize page ranges, split Chinese names and sort authors by pinyin.

## 0.2.6

- Preserve TikZ projection operators (`|-` and `-|`) and hyphenated node names in coordinate calculations passed to macros. Fix line breaks in `.pic` paths and indentation inside `coordinates` blocks.
- Carry short verbatim delimiters from the preamble into included chapters. Recognize a document that ends in an included file.
- Preserve code listings printed by Docstrip drivers and read legacy encodings declared in guarded preambles.
- Reduce peak memory in multi-file formatting and reuse more parser and project state. Read cached results one file at a time.

## 0.2.5

- Use `tift --encoding GBK paper.tex` to read and write a file in the specified encoding, overriding project settings and encoding comments.
- Single-chapter formatting and checks stop reading imports when the chapter's context is complete. Directory and multi-file runs share the full project traversal.
- Improve alignment and line breaks in equation arrays, matrices, proof trees, pseudocode, table headers, TikZ figures and CJK settings.
- Protect an entire environment with `% tift: skip`. Preserve literal strings, diagram arrows and accessibility text, and honor local redefinitions of minted commands.
- Directory runs include textual `.pgf` files. CLI downloads now contain a single executable in a ZIP (Windows) or tar.gz archive (Linux and macOS).

## 0.2.4

- Set the default prose width to 88 columns and indentation to two spaces. BibTeX string compaction is enabled by default.
- Use `wrap.columns` as the shared width for layout features. Replace numeric per-feature width settings with `alignment.wrap-rows`, `breaks.tikz-paths`, and BibTeX wrapping switches; remove the separate argument, math, tree, and bibliography column limits.
- Fold supported math inside nested table cells at the shared width and reduce excess padding in long aligned equations with empty columns.
- Honor `\endinput` when resolving declarations across project files. Reuse source analysis across eligible formatting stages to reduce repeated scans.

## 0.2.3

- Experimental: `tift init [PATH]` discovers independent TeX roots, writes `project.mains` to the project's `tift.toml`, and warms project analysis and caches. Use `--no-cache` to discover roots without touching persistent caches.
- Experimental: The `[project]` section now accepts `mains`, `encoding`, and `encodings`. `mains` lists document roots so their chapters are formatted with the root's declarations. `encoding` sets the default input encoding; `encodings` overrides it for exact files or directory prefixes relative to `tift.toml`, such as `encodings = { "chapters/" = "GBK" }`.
- Old cache entries are cleaned up automatically. Run `tift --clear-cache` to free space immediately; use `--cache-dir PATH` to choose a specific cache.
- Break long equations using the width available after alignment, including room for `align` row endings. Align trailing `\tag`, `\tag*`, `\notag`, and `\nonumber` with equation labels.
- Expand wide PGF settings, `tabularray` headers, class and package options, `enumitem` settings, TikZ or PGFPlots library lists, and long `tcolorbox` options at the configured column limit.
- Wrap long literal BibTeX text fields at word boundaries with `bibtex.concat-columns`, keeping protected groups and identifiers together. With BibTeX URL cleanup enabled, plain DOI resolver links in `doi` fields become identifiers.
- Select `inline`, `hanging`, or `auto` for description labels and paragraph titles. Wrapped footnotes use block indentation.
- Break long multi-author declarations at `\and`.
- Format KOMA-Script `.lco` letter options and MakeIndex `.ist` styles. Index style strings retain their literal spaces, escapes, and line breaks.
- Keep frame titles on the opening line, put inter-equation text on its own line in aligned displays, and preserve aligned columns after comments. Honor intentional line breaks before recognized arguments with a trailing `%`.

## 0.2.2

- Large books and theses start formatting sooner. Deeply nested chapter files no longer cause a stack overflow.
- Formatting again preserves custom comment blocks defined in local style files. It also keeps spacing in code listings and fixes unwanted changes to some equations and tables on a second pass.
- Fixed false “unclosed table” errors in documents that use custom commands with optional arguments. When a delimiter error is confined to one part of a file, tift points to that part and formats the rest.
- When you format an unsaved chapter in your editor, tift now respects the input encoding set by the parent XeTeX document.

## 0.2.1

- Read nested braces in xparse verbatim arguments and unbraced text-font arguments. Recognize balanced environment wrappers across file imports and explicit TeX group endings in wrapper definitions.
- Parse literal brackets in prose and simple TeX groups that cross an environment ending. Preserve doc macrocode, sim-os-menus terminal listings, and naive-ebnf grammar bodies.
- Indent nested Forest nodes and multiline conditional branches at their structural depth while preserving existing tree line breaks in the default mode.
- Recognize Forest's macro memoization command, preserve listings in its manual, and handle delayed code written by `\addtocontents`.
- Preserve numberedblock and PGF manual listings, path arguments in URL wrappers, and Xy-pic matrices. Track minipage wrappers, plain TeX loops, and algorithmicx block declarations with an empty starting name.
- Read legacy documents with explicit inputenc or CJK encodings and local inputs preceded by a literal XeTeX encoding assignment. Preserve the document's original encoding when formatting.
- Preserve spacing around sized math delimiters and handle a minus sign after a conditional or divisibility bar when wrapping equations.
- Support atomic in-place writes to long Windows paths and reduce repeated scanning of TeX commands and arguments.

## 0.2.0

- Format lines added or edited since a Git revision with `--changed-since <REV>`. Run `tift --diff --changed-since HEAD` to preview formatting across staged and unstaged edits. New, non-ignored input files are formatted in full.
- When wrapping display math, prefer line breaks between complete equations or inequalities. Preserve constructed control sequences and sized `\hbox` expressions during math layout.
- Keep references such as `Section \ref{sec:intro}`, `Eq. \eqref{eq:main}`, and `page \pageref{app:data}` together when they fit on a line. Preserve arara directive lines when wrapping comments.
- Preserve spaces in inline verbatim code inside BibTeX field values.
- Try different indentation widths or tabs in the browser Playground and see the formatted output update as you edit.

## 0.1.9

- Format classic BibTeX `.bst` styles with indented function bodies, compact field lists, and optional trailing-comment alignment.
- Format supported source types declared in `filecontents` and `filecontents*` using the same settings as standalone files. Set `bibtex.format-filecontents = false` to preserve the embedded source.
- Indent matched algpseudocode branches, loops, functions, and procedures inside `algorithmic`. Set `indent.algpseudocode = false` to preserve the original indentation.
- Keep consecutive same-row booktabs `\cmidrule` commands together by default. Set `breaks.split-cmidrules = true` for one rule per line.
- When wrapping prose, prefer nearby sentence endings and keep reference names and common number–unit pairs together. Enable `wrap.avoid-lone-last-word` to keep a short final pair of English words together. Wrapped comment lists use hanging indents.

## 0.1.8

- Align equation pairs and trailing labels in `align`, `alignat`, `aligned`, and related displays within the configured column budget. Use the three native column directions in `eqnarray`.
- Align tables using Unicode display widths and `\multicolumn` spans. Align equals signs in selected multiline command options by default.
- Finish nonempty, editable files with a newline by default. Set `output.final-newline = "preserve"` to retain the original end of file.
- Configure comment wrapping and alignment with `comments.wrap` and `comments.align-trailing`. Set file endings in `[output]`, the blank-line limit with `whitespace.blank-lines`, and replacement matching with `replacements[].match`.
- Format embedded bibliographies in `filecontents` and `filecontents*` using the same settings as standalone BibTeX files. Set `bibtex.format-filecontents = false` to preserve the embedded source.
- Align literal whitespace-separated PGFPlots tables by default. Set `breaks.pgfplots-tables = false` to preserve inline data or `breaks.pgfplots-named-tables = false` for named tables.
- Add source layout options for bibliography lists and concatenations, repeated command arguments, TikZ paths, and plotting coordinates.

## 0.1.7

- Collapse repeated spaces in ordinary LaTeX prose while preserving existing line breaks. Set `wrap.collapse-spaces = false` to keep repeated spaces. Comments, verbatim content, and literal command arguments retain their spacing.
- Collapse repeated spaces in ordinary BibTeX field values while preserving expression syntax, string definitions, and literal fields such as URLs and DOIs.
- Try LaTeX and BibTeX formatting in the [browser Playground](https://primex-06.github.io/tift/#playground), with taller source and output panels on desktop and mobile.

## 0.1.6

- Expand syntax and formatting coverage for expl3 literal data, hook callbacks, opaque source regions, and deeply nested environments.
- Improve repeated-format performance by reusing activity scans, borrowing expl3 call metadata, reducing opaque-marker allocations, and indexing cross-argument boundaries.
- Add regression coverage and release-mode benchmarks for syntax stability and real-corpus throughput.

## 0.1.5

- Improve TeX parsing for scoped expl3 syntax, conditionals, custom environments, and delayed command arguments. Preserve literal and macro-definition content across indentation, alignment, and math formatting.
- Preserve declared source encodings when reading and writing LaTeX and BibTeX files, including encoding declarations in header comments.
- Serialize concurrent writes and backup rotation for the same output path, using stable lock files alongside atomic file replacements.
- Refine BibTeX cleanup and normalization, and expand support for document, reference, key-definition, and code-listing commands.
- Improve project context, configuration handling, and persistent-cache behavior for the expanded syntax and encoding support.

## 0.1.4

- Configure horizontal formula spacing separately from display line breaks. Keep existing lines, join eligible display bodies onto one line, or wrap to a separate math width with optional operator priorities.
- Enable optional layout for multiline key/value assignments, table column specifications, literal `\foreach` lists, and `forest` and `qtree` bracket trees. These options preserve the previous layout by default.
- Preserve literal bodies in more code and pseudocode environments, including `algorithmic`, and recognize more custom listing declarations from minted, PythonTeX, codehigh, and tcolorbox.
- Expand support for document and scientific commands, including date and exercise settings, CJK authoring, equation helpers, mathpartir proofs, and physics2 matrices. Literal options and metadata retain their contents.
- Keep the hanging indentation of list prose when a long item title wraps. Reduce repeated parsing during indentation and math formatting.

## 0.1.3

- Expanded support for LaTeX packages, CJK writing, custom environments, and locally defined command signatures.
- Added `tift --dump-config` to export a complete starting configuration.
- Added optional cleanup for BibTeX entries, fields, titles, and URLs.

## 0.1.2

- Recognize literal xparse argument specifications, including delimited, optional and verbatim arguments, when parsing custom commands.
- Expand support for CJK packages including ctex, xeCJK and xpinyin. Recognize Unicode math symbols and distinguish text arguments inside formulas.

## 0.1.1

- Follow recognized table column specifications by default and add `wrap.mode = "rewrap"` to join and refold prose.
- Add controls for BibTeX normalization, field order, value delimiters and entry sorting.
- Add dedicated layout for formulas, algorithm2e, expl3 and DocStrip sources.

## 0.1.0

- Release the LaTeX and BibTeX formatter for Windows, Linux and macOS with configurable indentation, table and equation alignment, and prose wrapping. Preserve prose line breaks by default.

[All releases](https://github.com/PrimeX-06/tift/releases)
