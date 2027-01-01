use crate::{alignment, math_layout, syntax};

#[derive(Default)]
struct Scope {
    groups: Vec<usize>,
    arguments: usize,
    opaque_depth: Option<usize>,
}

impl Scope {
    fn scan(&mut self, line: &str) -> Option<()> {
        let mut cursor = 0;
        while let Some(&byte) = line.as_bytes().get(cursor) {
            match byte {
                b'\\' => {
                    let (name, end) = syntax::command_at(line, cursor)?;
                    let name = syntax::unstarred(name);
                    if matches!(
                        name,
                        "\\" | "cr"
                            | "crcr"
                            | "tabularnewline"
                            | "begin"
                            | "end"
                            | "intertext"
                            | "shortintertext"
                            | "noalign"
                            | "omit"
                            | "par"
                            | "verb"
                            | "Verb"
                            | "detokenize"
                            | "scantokens"
                            | "catcode"
                            | "obeylines"
                            | "obeyspaces"
                            | "endlinechar"
                    ) {
                        return None;
                    }
                    self.arguments = math_layout::command_signature(name)
                        .filter(|signature| {
                            signature
                                .domains
                                .bytes()
                                .all(|slot| matches!(slot, b'M' | b'I'))
                        })
                        .map_or(0, |signature| {
                            signature
                                .shape
                                .bytes()
                                .take_while(|slot| *slot == b'm')
                                .count()
                        });
                    cursor = end;
                    continue;
                }
                b'%' | b'$' | b'&' => return None,
                b'{' => {
                    self.groups.push(self.arguments.saturating_sub(1));
                    if self.arguments == 0 && self.opaque_depth.is_none() {
                        self.opaque_depth = Some(self.groups.len());
                    }
                    self.arguments = 0;
                }
                b'}' => {
                    if self.opaque_depth == Some(self.groups.len()) {
                        self.opaque_depth = None;
                    }
                    self.arguments = self.groups.pop()?;
                }
                b' ' | b'\t' => (),
                _ => self.arguments = 0,
            }
            cursor += 1;
        }
        Some(())
    }

    fn tight(&self, left: &str, right: &str, compact: bool) -> bool {
        self.opaque_depth.is_none()
            && (left.ends_with(['(', '['])
                || right.starts_with([')', ']'])
                || self.arguments > 0 && right.starts_with('{')
                || compact && math_layout::compact_continuation(right))
    }
}

pub(crate) fn flatten(text: &str, compact_math: bool) -> Option<String> {
    flatten_cell(text, compact_math, true)
}

pub(crate) fn flatten_cell(
    text: &str,
    compact_math: bool,
    keep_annotation_lines: bool,
) -> Option<String> {
    if !text.contains('\n') || text.contains("^^") {
        return None;
    }
    let mut joined = String::with_capacity(text.len());
    let mut scope = Scope::default();
    for line in text.lines() {
        let line = line.trim_matches([' ', '\t']);
        if line.is_empty() || line.ends_with('\\') {
            return None;
        }
        if !joined.is_empty() {
            if keep_annotation_lines && alignment::annotation_name(line).is_some() {
                return None;
            }
            if !scope.tight(&joined, line, compact_math) {
                joined.push(' ');
            }
        }
        scope.scan(line)?;
        joined.push_str(line);
    }
    scope.groups.is_empty().then_some(joined)
}
