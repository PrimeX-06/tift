//! File encodings, explicit TeX declarations, and lossless write guards.

use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use encoding_rs::Encoding;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    Utf8,
    Latin1,
    Viscii,
    Utf16Le,
    Utf16Be,
    Legacy(&'static Encoding),
}

// VISCII 1.1 (RFC 1456) assigns six C0 bytes to Vietnamese capitals.
// Its other ASCII positions and the ordering of its upper half are fixed.
static VISCII: LazyLock<[char; 256]> = LazyLock::new(|| {
    let mut table = ['\0'; 256];
    for byte in 0..=u8::MAX {
        table[usize::from(byte)] = char::from(byte);
    }
    for (byte, letter) in [
        (2, 'Ẳ'),
        (5, 'Ẵ'),
        (6, 'Ẫ'),
        (20, 'Ỷ'),
        (25, 'Ỹ'),
        (30, 'Ỵ'),
    ] {
        table[byte] = letter;
    }
    let upper = concat!(
        "ẠẮẰẶẤẦẨẬẼẸẾỀỂỄỆỐ",
        "ỒỔỖỘỢỚỜỞỊỎỌỈỦŨỤỲ",
        "Õắằặấầẩậẽẹếềểễệố",
        "ồổỗỠƠộờởịỰỨỪỬơớƯ",
        "ÀÁÂÃẢĂẳẵÈÉÊẺÌÍĨỳ",
        "ĐứÒÓÔạỷừửÙÚỹỵÝỡư",
        "àáâãảăữẫèéêẻìíĩỉ",
        "đựòóôõỏọụùúũủýợỮ",
    );
    for (slot, letter) in table[128..].iter_mut().zip(upper.chars()) {
        *slot = letter;
    }
    table
});

/// Unicode text for the formatter and the exact bytes used for write guards.
pub struct SourceFile {
    pub text: Arc<String>,
    original: Option<OriginalBytes>,
    codec: Codec,
    fallback: EncodingFallback,
}

#[derive(Clone)]
pub enum OriginalBytes {
    Text(Arc<String>),
    Encoded(Arc<Vec<u8>>),
}

impl OriginalBytes {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Encoded(bytes) => bytes,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EncodingFallback {
    UnicodeBuffer,
    Explicit,
    Utf8,
    TexDeclaration,
    DocstripDeclaration,
    Default(Codec),
}

#[derive(Clone, Copy)]
struct EncodedPoint {
    utf8: usize,
    before_shift: usize,
    after_shift: usize,
}

pub struct EncodingProbe {
    bom: Option<Codec>,
    declared: Result<Option<Codec>, String>,
    binary_pgf: bool,
}

impl EncodingProbe {
    pub(crate) fn new(path: &Path, bytes: &[u8], inspect_header: bool) -> Self {
        let bom = if bytes.starts_with(&[0xff, 0xfe]) {
            Some(Codec::Utf16Le)
        } else if bytes.starts_with(&[0xfe, 0xff]) {
            Some(Codec::Utf16Be)
        } else {
            None
        };
        let binary_pgf = SourceFile::pgf_image(path, bytes);
        let declared = if inspect_header && !binary_pgf {
            bom.map(|codec| codec.decode(bytes))
                .transpose()
                .and_then(|header| {
                    declared_codec(header.as_deref().map_or(bytes, str::as_bytes), bom)
                })
        } else {
            Ok(None)
        };
        Self {
            bom,
            declared,
            binary_pgf,
        }
    }

    pub(crate) fn inherited(&self, bytes: &[u8], label: &str) -> Result<Option<Codec>, String> {
        if self.binary_pgf || !matches!(self.declared, Ok(None)) {
            return Ok(None);
        }
        let codec = Codec::for_label(label, self.bom)?;
        self.check_bom(bytes, codec)?;
        Ok(Some(codec))
    }

    fn check_bom(&self, bytes: &[u8], codec: Codec) -> Result<(), String> {
        if self.bom.is_some_and(|bom| bom != codec)
            || bytes.starts_with(b"\xef\xbb\xbf") && codec != Codec::Utf8
        {
            return Err(format!(
                "{} encoding conflicts with the file BOM",
                codec.name()
            ));
        }
        Ok(())
    }
}

impl SourceFile {
    pub(crate) fn pgf_image(path: &Path, bytes: &[u8]) -> bool {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pgf"))
            && bytes.starts_with(b"PGF")
            && bytes
                .iter()
                .skip(3)
                .take(13)
                .any(|byte| byte.is_ascii_control() && !byte.is_ascii_whitespace())
    }
    pub(crate) fn buffer(
        path: &Path,
        bytes: Vec<u8>,
        project_label: Option<&str>,
        explicit: Option<&str>,
        editor: Option<&str>,
    ) -> Result<Self, String> {
        if explicit.is_some() || editor.is_some() {
            return Self::decode_snapshot(path, bytes, project_label.or(editor), explicit)
                .map_err(|(error, _)| error);
        }
        if let Some(label) = project_label {
            let bytes = if bytes.contains(&0) || Self::pgf_image(path, &bytes) {
                bytes
            } else {
                match String::from_utf8(bytes) {
                    Ok(text) => {
                        return Ok(Self {
                            text: Arc::new(text),
                            original: None,
                            codec: Codec::Utf8,
                            fallback: EncodingFallback::UnicodeBuffer,
                        });
                    }
                    Err(error) => error.into_bytes(),
                }
            };
            return Self::decode_snapshot(path, bytes, Some(label), None)
                .map_err(|(error, _)| error);
        }
        Self::decode_snapshot(path, bytes, None, None).map_err(|(error, _)| error)
    }
    pub(crate) fn validate_label(label: &str) -> Result<(), String> {
        Codec::for_label(label, Some(Codec::Utf16Le)).map(|_| ())
    }

    /// Decode a file with the importing document's optional encoding.
    ///
    /// # Errors
    /// Returns the original bytes with the error so another importer can try its own encoding.
    pub fn decode_snapshot(
        path: &Path,
        bytes: Vec<u8>,
        input_default: Option<&str>,
        explicit: Option<&str>,
    ) -> Result<Self, (String, Vec<u8>)> {
        let probe = EncodingProbe::new(path, &bytes, explicit.is_none());
        Self::decode_probed(path, bytes, input_default, explicit, &probe)
    }

    pub(crate) fn decode_probed(
        path: &Path,
        bytes: Vec<u8>,
        input_default: Option<&str>,
        explicit: Option<&str>,
        probe: &EncodingProbe,
    ) -> Result<Self, (String, Vec<u8>)> {
        let (codec, fallback) =
            match Self::select_codec(path, &bytes, input_default, explicit, probe) {
                Ok(codec) => codec,
                Err(error) => return Err((error, bytes)),
            };
        if codec == Codec::Utf8 {
            return match String::from_utf8(bytes) {
                Ok(text) => Ok(Self {
                    text: Arc::new(text),
                    original: None,
                    codec,
                    fallback,
                }),
                Err(error) => {
                    let bytes = error.as_bytes();
                    if matches!(
                        crate::FileKind::from_path(path),
                        Some(
                            crate::FileKind::Tex
                                | crate::FileKind::Tikz
                                | crate::FileKind::Style
                                | crate::FileKind::Class
                        )
                    ) && let Some(text) = mask_comment_bytes(bytes)
                    {
                        return Ok(Self {
                            text: Arc::new(text),
                            original: Some(OriginalBytes::Encoded(Arc::new(error.into_bytes()))),
                            codec,
                            fallback,
                        });
                    }
                    Err((invalid_utf8(bytes, error.utf8_error()), error.into_bytes()))
                }
            };
        }
        let text = match codec.decode_lossless(&bytes) {
            Ok(text) => text,
            Err(error) => return Err((error, bytes)),
        };
        Ok(Self {
            text: Arc::new(text),
            original: Some(OriginalBytes::Encoded(Arc::new(bytes))),
            codec,
            fallback,
        })
    }

    pub(crate) fn decode_inherited(
        original: OriginalBytes,
        codec: Codec,
        primary: Option<&Arc<Self>>,
    ) -> Result<Arc<Self>, String> {
        let fallback = EncodingFallback::Default(codec);
        if let Some(primary) = primary.filter(|source| source.codec == codec) {
            if primary.fallback == fallback {
                return Ok(Arc::clone(primary));
            }
            return Ok(Arc::new(Self {
                text: Arc::clone(&primary.text),
                original: primary.original.clone(),
                codec,
                fallback,
            }));
        }
        let (text, original) = if codec == Codec::Utf8 {
            let text = match original {
                OriginalBytes::Text(text) => text,
                OriginalBytes::Encoded(bytes) => Arc::new(
                    std::str::from_utf8(&bytes)
                        .map_err(|error| invalid_utf8(&bytes, error))?
                        .to_owned(),
                ),
            };
            (text, None)
        } else {
            let text = codec.decode_lossless(original.as_slice())?;
            (Arc::new(text), Some(original))
        };
        Ok(Arc::new(Self {
            text,
            original,
            codec,
            fallback,
        }))
    }

    fn select_codec(
        path: &Path,
        bytes: &[u8],
        input_default: Option<&str>,
        explicit: Option<&str>,
        probe: &EncodingProbe,
    ) -> Result<(Codec, EncodingFallback), String> {
        if probe.binary_pgf {
            return Err("binary PGF image".into());
        }
        let bootstrap = probe.bom;
        let (codec, fallback) = if let Some(label) = explicit {
            (
                Codec::for_label(label, bootstrap)?,
                EncodingFallback::Explicit,
            )
        } else if let Some(codec) = *probe.declared.as_ref().map_err(Clone::clone)? {
            (codec, EncodingFallback::Utf8)
        } else if let Some(label) = input_default {
            let codec = Codec::for_label(label, bootstrap)?;
            (codec, EncodingFallback::Default(codec))
        } else if let Some(bom) = bootstrap {
            return Err(format!(
                "{} BOM detected without an encoding declaration. Add % !TeX encoding = UTF-16 \
                    to the file header",
                bom.name()
            ));
        } else if bootstrap.is_none()
            && memchr::memchr(0x1b, bytes).is_some()
            && memchr::memmem::find(bytes, b"\x1b$B").is_some()
            && memchr::memmem::find(bytes, b"\x1b(B").is_some()
            && bytes.is_ascii()
        {
            let codec = Codec::Legacy(encoding_rs::ISO_2022_JP);
            (codec, EncodingFallback::Default(codec))
        } else if bootstrap.is_none() && std::str::from_utf8(bytes).is_err() {
            if crate::FileKind::from_path(path) == Some(crate::FileKind::Ist)
                && !bytes.starts_with(b"\xef\xbb\xbf")
                && !bytes.contains(&0)
            {
                (Codec::Latin1, EncodingFallback::Default(Codec::Latin1))
            } else if crate::FileKind::from_path(path) == Some(crate::FileKind::Dtx) {
                (
                    docstrip_codec(&String::from_utf8_lossy(bytes)).unwrap_or(Codec::Utf8),
                    EncodingFallback::DocstripDeclaration,
                )
            } else {
                (
                    tex_codec(&String::from_utf8_lossy(bytes)).unwrap_or(Codec::Utf8),
                    EncodingFallback::TexDeclaration,
                )
            }
        } else {
            (Codec::Utf8, EncodingFallback::Utf8)
        };
        probe.check_bom(bytes, codec)?;
        Ok((codec, fallback))
    }

    pub(crate) const fn codec(&self) -> Codec {
        self.codec
    }

    pub(crate) fn shared_bytes(&self) -> OriginalBytes {
        self.original
            .clone()
            .unwrap_or_else(|| OriginalBytes::Text(Arc::clone(&self.text)))
    }

    pub fn original_bytes(&self) -> &[u8] {
        self.original
            .as_ref()
            .map_or_else(|| self.text.as_bytes(), OriginalBytes::as_slice)
    }

    pub fn is_utf8(&self) -> bool {
        self.codec == Codec::Utf8 && self.original.is_none()
    }

    fn masked_comments(&self) -> bool {
        self.codec == Codec::Utf8 && self.original.is_some()
    }

    pub(crate) fn comment_warning(&self) -> Option<crate::Diagnostic> {
        if !self.masked_comments() {
            return None;
        }
        let start = self.text.find(char::REPLACEMENT_CHARACTER)?;
        let (line, column) = crate::format_error::line_position(&self.text[..start]);
        let count = (self.text.len() - self.original_bytes().len()) / 2;
        Some(crate::Diagnostic {
            severity: crate::Severity::Warning,
            message: format!(
                "invalid UTF-8 only in TeX comments; preserved {count} original byte(s) without transcoding (first at line {line}, column {column})"
            ),
            span: start..start + char::REPLACEMENT_CHARACTER.len_utf8(),
        })
    }

    pub fn encoding(&self) -> &'static str {
        self.codec.name()
    }

    pub fn encode<'a>(&'a self, text: &'a str) -> Result<Cow<'a, [u8]>, String> {
        if self.masked_comments() {
            return self.encode_comments(text, &crate::Config::default());
        }
        self.encode_text(text)
    }

    pub(crate) fn encode_with_config<'a>(
        &'a self,
        text: &'a str,
        config: &crate::Config,
    ) -> Result<Cow<'a, [u8]>, String> {
        if self.masked_comments() {
            self.encode_comments(text, config)
        } else {
            self.encode(text)
        }
    }

    fn encode_comments<'a>(
        &'a self,
        text: &'a str,
        config: &crate::Config,
    ) -> Result<Cow<'a, [u8]>, String> {
        let before = affected_comments(&self.text, config);
        if before.is_none() || before != affected_comments(text, config) {
            return Err(
                "invalid UTF-8 comment changed or became ambiguous; original bytes retained".into(),
            );
        }
        self.encode_text(text)
    }

    fn encode_text<'a>(&'a self, text: &'a str) -> Result<Cow<'a, [u8]>, String> {
        if text == self.text.as_str() {
            return Ok(Cow::Borrowed(self.original_bytes()));
        }
        if matches!(self.fallback, EncodingFallback::UnicodeBuffer) {
            return Ok(Cow::Borrowed(text.as_bytes()));
        }
        let bom = matches!(self.codec, Codec::Utf16Le | Codec::Utf16Be).then_some(self.codec);
        if !matches!(self.fallback, EncodingFallback::Explicit)
            && declared_codec(text.as_bytes(), bom)?.unwrap_or_else(|| match self.fallback {
                EncodingFallback::DocstripDeclaration => {
                    docstrip_codec(text).unwrap_or(Codec::Utf8)
                }
                EncodingFallback::TexDeclaration => tex_codec(text).unwrap_or(Codec::Utf8),
                EncodingFallback::Default(codec) => codec,
                _ => Codec::Utf8,
            }) != self.codec
        {
            return Err(
                "formatting changed the encoding magic comment; original bytes retained".into(),
            );
        }
        if self.masked_comments() {
            let mut bytes = Vec::with_capacity(text.len());
            let mut pieces = text.split(char::REPLACEMENT_CHARACTER);
            for byte in self
                .original_bytes()
                .utf8_chunks()
                .flat_map(|chunk| chunk.invalid())
            {
                bytes
                    .extend_from_slice(pieces.next().expect("validated comment marker").as_bytes());
                bytes.push(*byte);
            }
            bytes.extend_from_slice(pieces.next().expect("validated comment tail").as_bytes());
            return Ok(Cow::Owned(bytes));
        }
        let bytes = self.codec.encode(text)?;
        if !self.is_utf8() && self.codec.decode(&bytes)?.as_str() != text {
            return Err(format!(
                "formatted text cannot be encoded losslessly in {}; original bytes retained",
                self.codec.name()
            ));
        }
        Ok(bytes)
    }

    /// Translate a whole batch of diagnostic and trace ranges, including any BOM.
    pub(crate) fn original_spans<'a>(
        &self,
        mut ranges: impl Iterator<Item = &'a mut Range<usize>>,
    ) {
        if self.is_utf8() {
            return;
        }
        let Some(first) = ranges.next() else { return };
        let floor = |offset: usize| self.text.floor_char_boundary(offset.min(self.text.len()));
        let point = |utf8| EncodedPoint {
            utf8,
            before_shift: 0,
            after_shift: 0,
        };
        let Some(second) = ranges.next() else {
            let (start, end) = (floor(first.start), floor(first.end));
            let mut points = [point(start.min(end)), point(start.max(end))];
            let used = if start == end { 1 } else { 2 };
            self.translate_points(&mut points[..used]);
            *first = self.encoded_range(
                points[usize::from(start > end)],
                points[usize::from(start < end)],
            );
            return;
        };
        let ranges: Vec<_> = [first, second].into_iter().chain(ranges).collect();
        let mut points: Vec<_> = ranges
            .iter()
            .flat_map(|r| [point(floor(r.start)), point(floor(r.end))])
            .collect();
        points.sort_unstable_by_key(|point| point.utf8);
        points.dedup_by_key(|point| point.utf8);
        self.translate_points(&mut points);
        let lookup = |offset| {
            points[points
                .binary_search_by_key(&floor(offset), |p| p.utf8)
                .expect("requested endpoint")]
        };
        for range in ranges {
            *range = self.encoded_range(lookup(range.start), lookup(range.end));
        }
    }

    fn encoded_range(&self, start: EncodedPoint, end: EncodedPoint) -> Range<usize> {
        if self.codec == Codec::Legacy(encoding_rs::ISO_2022_JP) && start.utf8 >= end.utf8 {
            // An empty selection belongs after the shift into the next character's mode.
            end.after_shift..end.after_shift
        } else {
            start.after_shift..end.before_shift
        }
    }

    fn translate_points(&self, points: &mut [EncodedPoint]) {
        if self.codec == Codec::Legacy(encoding_rs::ISO_2022_JP) {
            self.map_jis_points(points);
        } else {
            self.map_stateless_points(points);
        }
    }

    fn map_jis_points(&self, points: &mut [EncodedPoint]) {
        let bytes = self.original_bytes();
        let mut encoded = 0;
        let mut width = 1;
        let mut points = points.iter_mut().peekable();
        for (at, _) in self
            .text
            .char_indices()
            .chain(std::iter::once((self.text.len(), '\0')))
        {
            let before = encoded;
            while bytes.get(encoded) == Some(&0x1b) {
                width = if bytes[encoded + 1] == b'$' { 2 } else { 1 };
                encoded += 3;
            }
            if let Some(point) = points.next_if(|point| point.utf8 == at) {
                point.before_shift = before;
                point.after_shift = encoded;
                if points.peek().is_none() {
                    break;
                }
            }
            encoded += width;
        }
    }

    fn map_stateless_points(&self, points: &mut [EncodedPoint]) {
        let mut previous = 0;
        let mut byte_offset = 0;
        let mut encoder = match self.codec {
            Codec::Legacy(codec) if !codec.is_single_byte() => Some(codec.new_encoder()),
            _ => None,
        };
        let mut buffer = [0; 4096];
        for point in points {
            let mut segment = &self.text[previous..point.utf8];
            if let Some(encoder) = &mut encoder {
                // Stateless multibyte legacy codecs have no shift/reset at a boundary.
                loop {
                    let (result, read, written) =
                        encoder.encode_from_utf8_without_replacement(segment, &mut buffer, false);
                    byte_offset += written;
                    match result {
                        encoding_rs::EncoderResult::InputEmpty => break,
                        encoding_rs::EncoderResult::OutputFull => segment = &segment[read..],
                        encoding_rs::EncoderResult::Unmappable(_) => {
                            unreachable!("validated round-trip encoding")
                        }
                    }
                }
            } else if self.masked_comments() {
                byte_offset +=
                    segment.len() - 2 * segment.matches(char::REPLACEMENT_CHARACTER).count();
            } else if matches!(self.codec, Codec::Utf16Le | Codec::Utf16Be) {
                byte_offset += segment.encode_utf16().count() * 2;
            } else {
                byte_offset += segment.chars().count();
            }
            point.before_shift = byte_offset;
            point.after_shift = byte_offset;
            previous = point.utf8;
        }
    }
}

fn mask_comment_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.contains(&0) || !bytes.contains(&b'%') {
        return None;
    }
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        if chunk.valid().contains(char::REPLACEMENT_CHARACTER) {
            return None;
        }
        text.push_str(chunk.valid());
        text.extend(std::iter::repeat_n(
            char::REPLACEMENT_CHARACTER,
            chunk.invalid().len(),
        ));
    }
    affected_comments(&text, &crate::Config::default())?;
    Some(text)
}

fn affected_comments<'a>(text: &'a str, config: &crate::Config) -> Option<Vec<&'a str>> {
    let protected = crate::syntax::protected_ranges(text, config).ok()?;
    let tree = crate::tex_cst::Cst::lex(text, false, &protected);
    let mut comments = Vec::new();
    let mut end = 0;
    for (at, _) in text.match_indices(char::REPLACEMENT_CHARACTER) {
        if at < end {
            continue;
        }
        let token = tree.token_at(at)?;
        let comment = token.text(text);
        if token.kind != crate::tex_cst::Kind::Comment || !comment.starts_with('%') {
            return None;
        }
        end = token.range.end;
        comments.push(comment.trim_end_matches([' ', '\t']));
    }
    Some(comments)
}

fn invalid_utf8(bytes: &[u8], error: std::str::Utf8Error) -> String {
    let at = error.valid_up_to();
    let prefix = std::str::from_utf8(&bytes[..at]).expect("validated UTF-8 prefix");
    let (line, column) = crate::format_error::line_position(prefix);
    let hint = if prefix.trim_start_matches('\u{feff}').is_ascii() {
        "check the file encoding"
    } else {
        "check for mixed encodings"
    };
    format!(
        "invalid UTF-8 at byte {at} (0x{:02X}, line {line}, column {column}); {hint} or specify a single encoding with --encoding or a header magic comment",
        bytes[at]
    )
}

fn declared_codec(bytes: &[u8], bom: Option<Codec>) -> Result<Option<Codec>, String> {
    let mut codec = None;
    for declaration in magic_encodings(bytes)? {
        let next = Codec::for_label(&declaration, bom)?;
        if codec.is_some_and(|previous| previous != next) {
            return Err("conflicting encoding magic comments in the file header".into());
        }
        codec = Some(next);
    }
    Ok(codec)
}

/// Docstrip assembles package and driver preambles from guarded source lines.
/// Use a consistent inputenc option across the extracted preambles.
fn docstrip_codec(source: &str) -> Option<Codec> {
    static LOAD: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r"^\s*\\(?:RequirePackage|usepackage)\s*\[([\w-]+)\]\s*\{(?:inputenc|luainputenc|\\ifluatex\s+lua\\fi\s+inputenc)\}\s*(?:%.*)?$"
    ).expect("literal docstrip input encoding")
    });
    if let Some(codec) = tex_codec(source) {
        return Some(codec);
    }
    let mut selected = None;
    let mut guards = Vec::new();
    for line in source.lines().map(str::trim) {
        if let Some(guard) = line.strip_prefix("%<*").and_then(|s| s.split_once('>')) {
            guards.push(guard.0);
        } else if let Some(guard) = line.strip_prefix("%</").and_then(|s| s.split_once('>')) {
            if guards.pop() != Some(guard.0) {
                return None;
            }
        } else if !guards.is_empty()
            && let Some(load) = LOAD.captures(line)
        {
            let codec = Codec::for_label(&load[1], None).ok()?;
            if selected.replace(codec).is_some_and(|old| old != codec) {
                return None;
            }
        }
    }
    selected
}

/// Only literal, unconditional package loads in the opening preamble select
/// a fallback. A quoted command in a macro, example or comment is inert.
fn tex_codec(source: &str) -> Option<Codec> {
    let preamble = preamble_encodings(source)?;
    if preamble.loads_cjk && source.contains(r"\begin{CJK") {
        return cjk_document_codec(source)
            .filter(|codec| preamble.codec.is_none_or(|other| other == *codec));
    }
    preamble.codec
}

/// inputenc remains active when TeX opens a child file. A CJK environment
/// and an editor's file-local encoding have different lifetimes.
pub fn inputenc_at_loader(prefix: &str) -> Option<&'static str> {
    if !(prefix.contains("inputenc") || prefix.contains("{eskd")) {
        return None;
    }
    preamble_encodings(prefix)?.codec.map(Codec::name)
}

struct PreambleEncodings {
    codec: Option<Codec>,
    loads_cjk: bool,
}

fn preamble_encodings(source: &str) -> Option<PreambleEncodings> {
    static COMMENT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"%[^\r\n]*(?:\r\n?|\n|\z)").expect("TeX comment"));
    static LOAD: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?x)\A (?:\s|%[^\r\n]*(?:[\r\n]|\z))* \\(documentclass|usepackage|RequirePackage)
        (?:\s|%[^\r\n]*[\r\n])* (?:\[((?:[^\]\\%]|%[^\r\n]*[\r\n])*)\](?:\s|%[^\r\n]*[\r\n])*)?
        \{([A-Za-z0-9.,_\x20-]+)\}(?:\s*\[[0-9/.-]+\])?",
        )
        .expect("package declaration")
    });
    // Common literal declarations before inputenc. Keep this prefix grammar
    // closed so a package load inside a definition or conditional stays inert.
    static SETUP: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?x)\A (?:\s|%[^\r\n]*(?:[\r\n]|\z))* \\ (?:
            (?:listfiles|makeindex)\b
            | (?P<companion>(?:Start|Stop)ShownPreambleCommands)\b
            | PassOptionsToClass\s*\{[A-Za-z0-9.,=_-]+\}\s*\{[a-zA-Z0-9._-]+\}
            | renewcommand\s*\{\\familydefault\}\s*\{\\(?:sfdefault|rmdefault|ttdefault)\}
            | (?:newcommand|providecommand)\*?\s*\{\\[A-Za-z]+\}\s*\{[A-Za-z0-9._-]+\}
            | (?:renewcommand\s*\{\\(?:rmdefault|sfdefault|ttdefault)\}
                | (?:e?def)\s*\\my[A-Za-z]+)
                \s*\{[A-Za-z0-9._-]+\}
            | (?:ProvidesFile|NeedsTeXFormat)\s*\{[A-Za-z0-9._-]+\}
                (?:(?:\s|%[^\r\n]*(?:[\r\n]|\z))*\[[^\]\\%{}]*\])?
            | pagestyle\s*\{[A-Za-z]+\}
            | setcounter\s*\{[A-Za-z]+\}\s*\{-?[0-9]+\}
            | (?:setlength|addtolength)\s*(?:\\[A-Za-z]+|\{\\[A-Za-z]+\})
                \s*\{-?[0-9.]+[a-z]{2}\}
        )",
        )
        .expect("literal preamble setup")
    });
    if source.contains(r"\inputencoding") || source.contains(r"\XeTeXinputencoding") {
        return None;
    }
    let mut rest = source;
    let mut selected = None;
    let mut cjk = false;
    let mut companion_markers = false;
    let mut beamer = false;
    loop {
        let Some(load) = LOAD.captures(rest) else {
            if beamer && let Some(end) = beamer_style_end(rest) {
                rest = &rest[end..];
                continue;
            }
            // ttctexa defines these two example-preamble markers as \relax.
            if let Some(setup) = SETUP.captures(rest)
                && (companion_markers || setup.name("companion").is_none())
            {
                rest = &rest[setup.get(0)?.end()..];
                continue;
            }
            break;
        };
        if &load[1] == "documentclass" {
            beamer = &load[3] == "beamer";
            companion_markers = &load[3] == "ttctexa";
            if matches!(&load[3], "eskdtext" | "eskdtab" | "eskdgraph")
                && let Some(options) = load.get(2)
            {
                for label in COMMENT
                    .replace_all(options.as_str(), "")
                    .split(',')
                    .map(str::trim)
                {
                    if matches!(
                        label,
                        "koi8-r" | "koi8-u" | "cp1251" | "iso8859-5" | "cp866" | "utf8" | "utf-8"
                    ) {
                        let codec = Codec::for_label(label, None).ok()?;
                        if selected.replace(codec).is_some_and(|first| first != codec) {
                            return None;
                        }
                    }
                }
            }
        } else {
            for package in load[3].split(',').map(str::trim) {
                if package == "inputenc" {
                    let label = COMMENT.replace_all(load.get(2)?.as_str(), "");
                    let codec = Codec::for_label(label.trim(), None).ok()?;
                    if selected.is_some_and(|previous| previous != codec) {
                        return None;
                    }
                    selected = Some(codec);
                }
                cjk |= package == "CJK";
            }
        }
        rest = &rest[load.get(0)?.end()..];
    }
    Some(PreambleEncodings {
        codec: selected,
        loads_cjk: cjk,
    })
}

// Beamer templates commonly select a theme before declaring inputenc. Only
// consume presentation settings with literal arguments, including mode groups
// consisting entirely of such settings. Never inspect a conditional payload
// for encoding declarations.
fn beamer_style_end(source: &str) -> Option<usize> {
    fn setting(source: &str, start: usize) -> Option<usize> {
        let (name, mut end) = crate::syntax::command_at(source, start)?;
        let shape = match name {
            "usetheme" | "usefonttheme" | "usecolortheme" | "useinnertheme" | "useoutertheme" => {
                "om"
            }
            "setbeamercovered" | "setbeamersize" | "setbeamertemplate" => "m",
            "setbeamerfont" | "setbeamerfont*" | "setbeamercolor" | "setbeamercolor*" => "mm",
            _ => return None,
        };
        end = crate::syntax::arguments::signature_end(source, end, shape)?;
        if name == "setbeamertemplate" {
            let next = crate::trivia::skip(source, end);
            end = match source.as_bytes().get(next)? {
                b'[' => crate::syntax::arguments::signature_end(source, next, "oo")?,
                b'{' => crate::syntax::balanced_end(source, next, b'{', b'}')?,
                _ => return None,
            };
        }
        Some(end)
    }
    let start = crate::trivia::skip(source, 0);
    if let Some(rest) = source[start..].strip_prefix(r"\mode<presentation>") {
        let open = crate::trivia::skip(source, source.len() - rest.len());
        let end = crate::syntax::balanced_end(source, open, b'{', b'}')?;
        let body = &source[open + 1..end - 1];
        let mut at = crate::trivia::skip(body, 0);
        while at < body.len() {
            at = crate::trivia::skip(body, setting(body, at)?);
        }
        Some(end)
    } else {
        setting(source, start)
    }
}

/// A CJK encoding is local to its environment. Use one file codec only when
/// all non-ASCII data lies inside matching literal CJK environments.
fn cjk_document_codec(source: &str) -> Option<Codec> {
    static HEADER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\A\s*(?:\[[a-zA-Z0-9-]+\]\s*)?\{([a-zA-Z0-9_-]+)\}")
            .expect("CJK encoding argument")
    });
    let config = crate::Config::default();
    let syntax = crate::syntax::compile(&config.syntax).ok()?;
    let mut selected = None;
    let mut active = None;
    let mut outside = 0;
    let ranges = crate::syntax::protected_ranges_with_syntax(source, &config, &syntax).ok()?;
    for token in crate::syntax::lex_layout_ranges(source, &config, &syntax, &ranges).ok()? {
        if !matches!(
            token.kind,
            crate::syntax::TokenKind::BeginEnvironment | crate::syntax::TokenKind::EndEnvironment
        ) {
            continue;
        }
        let Some((name @ ("CJK" | "CJK*"), begin, end)) = token.environment_at(source) else {
            continue;
        };
        if begin {
            if active.is_some() || !source[outside..token.span.start].is_ascii() {
                return None;
            }
            let header = HEADER.captures(&source[end..])?;
            let codec = Codec::for_label(&header[1], None).ok()?;
            if selected.is_some_and(|previous| previous != codec) {
                return None;
            }
            selected = Some(codec);
            active = Some(name.to_owned());
        } else {
            if active.take().as_deref() != Some(name) {
                return None;
            }
            outside = end;
        }
    }
    selected.filter(|_| active.is_none() && source[outside..].is_ascii())
}

impl Codec {
    fn decode_lossless(self, bytes: &[u8]) -> Result<String, String> {
        let text = self.decode(bytes)?;
        if self.encode(&text)? != bytes {
            return Err(format!(
                "{} input cannot be decoded and re-encoded without changing its bytes",
                self.name()
            ));
        }
        Ok(text)
    }

    fn for_label(label: &str, bom: Option<Self>) -> Result<Self, String> {
        let normalized = label.to_ascii_lowercase().replace(['-', '_', ' '], "");
        let codec = match normalized.as_str() {
            "utf8" | "utf8x" | "utf8bom" => Self::Utf8,
            "latin1" | "isolatin1" | "iso88591" | "isoir100" => Self::Latin1,
            "viscii" | "csviscii" | "viscii1.11" => Self::Viscii,
            "utf16" => bom.ok_or("UTF-16 requires a BOM to determine byte order")?,
            "utf16le" => Self::Utf16Le,
            "utf16be" => Self::Utf16Be,
            _ => {
                let alias = match normalized.as_str() {
                    "ansinew" | "windowslatin1" => "windows-1252",
                    "latin2" | "isolatin2" => "iso-8859-2",
                    "latin3" => "iso-8859-3",
                    "latin4" => "iso-8859-4",
                    "latin7" => "iso-8859-13",
                    "latin5" => "iso-8859-9",
                    "latin9" | "isolatin9" => "iso-8859-15",
                    "latin10" => "iso-8859-16",
                    "applemac" | "macosroman" | "macroman" => "macintosh",
                    "windowscyrillic" => "windows-1251",
                    "eucchina" => "gbk",
                    "eucjapan" | "eucjp" => "euc-jp",
                    "euckorea" | "euckr" => "euc-kr",
                    "shiftjis" => "shift_jis",
                    "cp950" | "big5hkscs" => "big5",
                    "koi8u" => "koi8-u",
                    "thaitis620" => "tis-620",
                    _ => label,
                };
                let encoding = Encoding::for_label(alias.as_bytes())
                    .or_else(|| {
                        normalized.strip_prefix("windows").and_then(|code| {
                            Encoding::for_label(format!("windows-{code}").as_bytes())
                        })
                    })
                    .filter(|encoding| {
                        ![
                            encoding_rs::REPLACEMENT,
                            encoding_rs::UTF_16LE,
                            encoding_rs::UTF_16BE,
                        ]
                        .contains(encoding)
                    })
                    .ok_or_else(|| format!("unsupported encoding: {label}"))?;
                if encoding == encoding_rs::UTF_8 {
                    Self::Utf8
                } else {
                    Self::Legacy(encoding)
                }
            }
        };
        Ok(codec)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Latin1 => "ISO-8859-1",
            Self::Viscii => "VISCII",
            Self::Utf16Le => "UTF-16LE",
            Self::Utf16Be => "UTF-16BE",
            Self::Legacy(encoding) => encoding.name(),
        }
    }

    fn decode(self, bytes: &[u8]) -> Result<String, String> {
        let invalid = || format!("invalid {} input; original bytes retained", self.name());
        match self {
            Self::Utf8 => String::from_utf8(bytes.to_vec()).map_err(|_| invalid()),
            Self::Latin1 => Ok(bytes.iter().map(|&byte| char::from(byte)).collect()),
            Self::Viscii => Ok(bytes
                .iter()
                .map(|&byte| VISCII[usize::from(byte)])
                .collect()),
            Self::Utf16Le | Self::Utf16Be => {
                if !bytes.len().is_multiple_of(2) {
                    return Err(invalid());
                }
                let words = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| {
                        if self == Self::Utf16Le {
                            u16::from_le_bytes([pair[0], pair[1]])
                        } else {
                            u16::from_be_bytes([pair[0], pair[1]])
                        }
                    })
                    .collect::<Vec<_>>();
                String::from_utf16(&words).map_err(|_| invalid())
            }
            Self::Legacy(encoding) => encoding
                .decode_without_bom_handling_and_without_replacement(bytes)
                .map(Cow::into_owned)
                .ok_or_else(invalid),
        }
    }

    fn encode(self, text: &str) -> Result<Cow<'_, [u8]>, String> {
        let unrepresentable = || {
            format!(
                "formatted text cannot be represented in {}; original bytes retained",
                self.name()
            )
        };
        match self {
            Self::Utf8 => Ok(Cow::Borrowed(text.as_bytes())),
            Self::Latin1 => text
                .chars()
                .map(|character| u8::try_from(character as u32).map_err(|_| unrepresentable()))
                .collect::<Result<Vec<_>, _>>()
                .map(Cow::Owned),
            Self::Viscii => text
                .chars()
                .map(|ch| {
                    if ch.is_ascii() && VISCII[ch as usize] == ch {
                        return Ok(ch as u8);
                    }
                    (0..=u8::MAX)
                        .find(|&byte| VISCII[usize::from(byte)] == ch)
                        .ok_or_else(unrepresentable)
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Cow::Owned),
            Self::Utf16Le | Self::Utf16Be => Ok(Cow::Owned(
                text.encode_utf16()
                    .flat_map(|word| {
                        if self == Self::Utf16Le {
                            word.to_le_bytes()
                        } else {
                            word.to_be_bytes()
                        }
                    })
                    .collect(),
            )),
            Self::Legacy(encoding) => {
                let (encoded, _, errors) = encoding.encode(text);
                if errors {
                    Err(unrepresentable())
                } else {
                    Ok(encoded)
                }
            }
        }
    }
}

fn emacs_codec(label: &str) -> String {
    let label = label.trim().to_ascii_lowercase();
    ["-unix", "-dos", "-mac"]
        .iter()
        .find_map(|suffix| label.strip_suffix(suffix))
        .unwrap_or(&label)
        .to_owned()
}

fn emacs_footer_encodings(bytes: &[u8]) -> Vec<String> {
    let mut labels = Vec::new();
    // Emacs recognizes a Local Variables block at the end of the file.
    // Every line must use the same comment prefix as the opening marker.
    let tail = &bytes[bytes.len().saturating_sub(3000)..];
    if memchr::memmem::rfind(tail, b"Local Variables:").is_some() {
        let mut lines = tail.rsplit(|&ch| ch == b'\n').map(<[u8]>::trim_ascii);
        if let Some(last) = lines.find(|line| !line.is_empty())
            && let Some(prefix) = last.strip_suffix(b"End:")
            && prefix.trim_ascii().starts_with(b"%")
            && prefix
                .iter()
                .all(|ch| *ch == b'%' || ch.is_ascii_whitespace())
        {
            let mut block = Vec::new();
            for line in lines {
                let Some(field) = line.strip_prefix(prefix) else {
                    break;
                };
                if field == b"Local Variables:" {
                    labels.extend(block);
                    break;
                }
                if let Some(label) = field.strip_prefix(b"coding:")
                    && let Ok(label) = std::str::from_utf8(label.trim_ascii())
                {
                    block.push(emacs_codec(label));
                }
            }
        }
    }
    labels
}

fn magic_encodings(bytes: &[u8]) -> Result<Vec<String>, String> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let mut labels = emacs_footer_encodings(bytes);
    let line_ends = memchr::memchr2_iter(b'\r', b'\n', bytes)
        .filter(|&end| bytes[end] == b'\n' || bytes.get(end + 1) != Some(&b'\n'))
        .chain(std::iter::once(bytes.len()));
    let mut start = 0;
    for (line_number, end) in line_ends.take(20).enumerate() {
        let line = bytes[start..end].trim_ascii();
        start = end + 1;
        if line.is_empty() {
            continue;
        }
        // A first-line Emacs modeline may follow TeX code on the same line.
        let comment = line.strip_prefix(b"%").or_else(|| {
            (line_number == 0).then_some(())?;
            let at = memchr::memchr(b'%', line)?;
            let tail = line[at + 1..].trim_ascii();
            (tail.starts_with(b"-*-") && tail.ends_with(b"-*-")).then_some(tail)
        });
        let Some(comment) = comment else {
            break;
        };
        let ascii_end = comment
            .iter()
            .position(|byte| !byte.is_ascii())
            .unwrap_or(comment.len());
        let ascii_only = ascii_end == comment.len();
        let comment = std::str::from_utf8(&comment[..ascii_end])
            .expect("the prefix ends before the first non-ASCII byte")
            .trim();
        let lower = comment.to_ascii_lowercase();
        // Some TeX manuals mark the source codec inside a bordered comment.
        let banner = lower.trim_matches('%').trim();
        if ascii_only
            && let Some(rest) = banner.strip_prefix("this file is encoded in ")
            && let Some(label) = rest.split_ascii_whitespace().next()
            && label.starts_with("iso-8859-")
            && label["iso-8859-".len()..]
                .bytes()
                .all(|ch| ch.is_ascii_digit())
        {
            labels.push(label.to_owned());
            continue;
        }
        if ascii_only
            && let Some(number) = banner.strip_prefix("encodage iso 8859-")
            && !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
        {
            labels.push(format!("iso-8859-{number}"));
            continue;
        }
        if line_number < 2
            && ascii_only
            && let Some(modeline) = banner
                .strip_prefix("-*-")
                .and_then(|s| s.strip_suffix("-*-"))
        {
            for field in modeline.split(';') {
                if let Some(label) = field.trim().strip_prefix("coding:") {
                    labels.push(emacs_codec(label));
                }
            }
            continue;
        }
        let setting = if let Some(tex) = lower.strip_prefix('!') {
            let tex = tex.trim_start();
            let Some(setting) = tex
                .strip_prefix("tex")
                .filter(|rest| rest.starts_with(char::is_whitespace))
            else {
                continue;
            };
            setting.trim_start()
        } else {
            lower.as_str()
        };
        let Some(value) = setting.strip_prefix("encoding") else {
            continue;
        };
        let Some(value) = value.trim_start().strip_prefix(['=', ':']) else {
            continue;
        };
        let value = value.trim();
        let label = value.strip_suffix(" unicode").unwrap_or(value).trim();
        if !ascii_only
            || label.is_empty()
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_. ".contains(&byte))
        {
            return Err("invalid encoding magic comment in the file header".into());
        }
        labels.push(label.to_owned());
    }
    Ok(labels)
}
