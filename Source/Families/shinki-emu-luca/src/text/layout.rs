//! Message-window text: inline tags, metric-based wrapping and clock-driven
//! reveal.
//!
//! Message text is a plain string with inline markup (`tasks/LUCA-SPEC.md`
//! §4.16). Parsing turns it into a [`Document`] of printable characters and
//! control tokens, wrapping turns that into positioned lines using the
//! `FONT__INFO` metrics of one em size, and [`TextFeed`] reveals the characters
//! at a host-clock rate with pauses where the script asked for one.
//!
//! A tag this layer does not understand is counted and its bytes are kept as
//! literal characters, except for a span whose text would otherwise be lost;
//! nothing is dropped silently, because dropped characters would shift the
//! reveal count that the host uses to drive the message window.

use std::collections::BTreeMap;

use crate::font::metrics::{MetricsTable, punctuation_class};

/// Colour from `$C[rrggbb]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rgb {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

impl Rgb {
    /// Parse six lowercase or uppercase hex digits.
    fn parse(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        if text.len() != 6 {
            return None;
        }
        let mut value = 0u32;
        for digit in text.chars() {
            value = value * 16 + digit.to_digit(16)?;
        }
        Some(Self {
            red: (value >> 16) as u8,
            green: (value >> 8) as u8,
            blue: value as u8,
        })
    }
}

/// Presentation attributes that apply to one glyph.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub color: Option<Rgb>,
    pub size: Option<u16>,
    /// Secondary value carried by the parenthesized size form, if present.
    pub size_option: Option<u16>,
}

/// One parsed element of a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    /// A printable character with the style in force.
    Char { ch: char, style: Style },
    /// A base text with its ruby annotation, already stripped of markup.
    Ruby {
        base: String,
        ruby: String,
        style: Style,
    },
    /// A hard line break (`$d`, `$n` and a literal newline).
    Break,
    /// A pause that waits for the host (`$w`).
    Pause,
    /// Inline font size in pixels. Zero resets the base face.
    Size(u16),
    /// A variable substitution (`$(id)`). The value lives in the VM state, so
    /// layout leaves it unmeasured and the host draws it once it is known.
    Variable(u16),
}

/// A parsed message: one speaker label, the tokens and the tag statistics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Document {
    /// Leading `@name@` label, if the text starts with one.
    pub speaker: Option<String>,
    pub tokens: Vec<Token>,
    /// Ruby spans seen.
    pub rubies: usize,
    /// Bold spans seen.
    pub bolds: usize,
    /// Colour changes seen.
    pub colours: usize,
    /// Inline type size changes, including resets.
    pub size_changes: usize,
    /// Variable substitutions seen.
    pub variables: usize,
    /// Tags recognised as markup but not understood, keyed by their first
    /// character.
    pub unsupported: BTreeMap<char, usize>,
}

impl Document {
    /// Number of printable characters, which is also the reveal count at which
    /// the message is complete.
    pub fn characters(&self) -> usize {
        self.tokens
            .iter()
            .map(|token| match token {
                Token::Char { .. } => 1,
                Token::Ruby { base, .. } => base.chars().count(),
                _ => 0,
            })
            .sum()
    }

    /// Offsets, in characters, at which the document pauses.
    pub fn pauses(&self) -> Vec<usize> {
        let mut offsets = Vec::new();
        let mut count = 0usize;
        for token in &self.tokens {
            match token {
                Token::Char { .. } => count += 1,
                Token::Ruby { base, .. } => count += base.chars().count(),
                Token::Pause => offsets.push(count),
                Token::Break | Token::Size(_) | Token::Variable(_) => {}
            }
        }
        offsets
    }
}

/// Parse one message text slot.
///
/// The grammar follows the tag inventory recorded in `tasks/LUCA-SPEC.md`
/// §4.16. The function never fails: markup it cannot read becomes literal text
/// plus an entry in [`Document::unsupported`], so a malformed line still shows
/// up in the window.
pub fn parse(raw: &str) -> Document {
    let chars: Vec<char> = raw.chars().collect();
    let mut document = Document::default();
    let mut style = Style::default();
    let mut at = 0usize;

    // Every recorded speaker label is a leading `@name@`; a label anywhere else
    // is ordinary text.
    while let Some(label) = speaker_label(&chars, at) {
        if document.speaker.is_none() {
            document.speaker = Some(label.to_string());
        }
        at += label.chars().count() + 2;
    }

    while at < chars.len() {
        let ch = chars[at];
        if ch == '\n' {
            document.tokens.push(Token::Break);
            at += 1;
            continue;
        }
        if ch == '['
            && let Some(tag) = crate::text::markup::tag_at(&chars, at)
        {
            // Conditional tags are markup. When this parser is called without
            // VM state the tag spelling is dropped and its body kept so the
            // raw markup can never reach the screen.
            for &body_ch in &chars[tag.body_start..tag.body_end] {
                match body_ch {
                    '\n' => document.tokens.push(Token::Break),
                    _ => document.tokens.push(Token::Char { ch: body_ch, style }),
                }
            }
            at = tag.end;
            continue;
        }
        if ch != '$' {
            document.tokens.push(Token::Char { ch, style });
            at += 1;
            continue;
        }

        let next = chars.get(at + 1).copied();
        match next {
            Some('d') | Some('n') => {
                document.tokens.push(Token::Break);
                at += 2;
            }
            Some('w') => {
                document.tokens.push(Token::Pause);
                at += 2;
            }
            Some('S') => {
                let (id, consumed) = size_argument(&chars, at + 2);
                let argument = &chars[at+2..at+2+consumed];
                style.size_option = argument.iter().position(|c| *c==',').and_then(|at|{
                    argument[at+1..].iter().take_while(|c|c.is_ascii_digit()).collect::<String>().parse().ok()
                });
                style.size = (id!=0).then_some(id);
                document.size_changes += 1;
                document.tokens.push(Token::Size(id));
                at += 2 + consumed;
            }
            // `$(id)` inserts a variable's value. Its width depends on the
            // value, so layout reserves nothing and the host measures it.
            Some('(') => {
                let mut cursor = at + 2;
                let mut id = 0u32;
                let mut digits = 0usize;
                while let Some(digit) = chars.get(cursor).and_then(|ch| ch.to_digit(10)) {
                    id = id.saturating_mul(10).saturating_add(digit);
                    cursor += 1;
                    digits += 1;
                }
                if digits > 0 && chars.get(cursor) == Some(&')') {
                    document.variables += 1;
                    document.tokens.push(Token::Variable(
                        u16::try_from(id).unwrap_or(u16::MAX),
                    ));
                    at = cursor + 1;
                } else {
                    note_unsupported(&mut document, '(');
                    push_literal(&mut document, &chars[at..(at + 2).min(chars.len())], style);
                    at += 2;
                }
            }
            Some('C') => {
                if let Some((colour, consumed)) = colour_argument(&chars, at + 2)
                    .or_else(|| colour_triplet_argument(&chars, at + 2))
                {
                    document.colours += 1;
                    style.color = colour;
                    at += 2 + consumed;
                } else {
                    note_unsupported(&mut document, 'C');
                    push_literal(&mut document, &chars[at..(at + 2).min(chars.len())], style);
                    at += 2;
                }
            }
            Some('[') => {
                at = span(&chars, at, style, &mut document);
            }
            // `$I` carries an index and a brace block whose meaning is not
            // established. The tag is markup rather than text, so it is
            // dropped and counted instead of being shown verbatim.
            Some('I') => {
                note_unsupported(&mut document, 'I');
                at = skip_argument(&chars, at + 2);
            }
            // `$A` outside a span carries a small numeric argument; the same
            // head is used inside a ruby annotation. Its effect is not
            // established, so the tag is dropped and counted.
            Some('A') => {
                note_unsupported(&mut document, 'A');
                at = skip_argument(&chars, at + 2);
            }
            Some(other) => {
                note_unsupported(&mut document, other);
                push_literal(&mut document, &chars[at..(at + 2).min(chars.len())], style);
                at += 2;
            }
            None => {
                document.tokens.push(Token::Char { ch, style });
                at += 1;
            }
        }
    }

    document
}

/// Read a leading `@name@` label starting at `at`.
fn speaker_label(chars: &[char], at: usize) -> Option<String> {
    if chars.get(at) != Some(&'@') {
        return None;
    }
    let rest = &chars[at + 1..];
    let end = rest.iter().position(|ch| *ch == '@')?;
    if end == 0 {
        return None;
    }
    let label: String = rest[..end].iter().collect();
    if label.chars().any(char::is_control) {
        return None;
    }
    Some(label)
}

/// Read the argument of `$S`: an optional `(` list of digits `)` or up to three
/// bare digits. Returns the identifier and the number of characters consumed.
fn size_argument(chars: &[char], at: usize) -> (u16, usize) {
    let digits = |from: usize| -> (u32, usize) {
        let mut value = 0u32;
        let mut count = 0usize;
        while count<3 && let Some(digit) = chars.get(from + count).and_then(|ch| ch.to_digit(10)) {
            value = value.saturating_mul(10).saturating_add(digit);
            count += 1;
        }
        (value, count)
    };

    if chars.get(at) == Some(&'(') {
        let mut value = 0u32;
        let mut cursor = at + 1;
        loop {
            match chars.get(cursor) {
                Some(')') => {
                    return (u16::try_from(value).unwrap_or(u16::MAX), cursor + 1 - at);
                }
                Some(',') => {
                    // Only the first number is kept; the rest is opaque, so the
                    // digits after the comma are skipped instead of appended.
                    while !matches!(chars.get(cursor), None | Some(')')) {
                        cursor += 1;
                    }
                }
                Some(ch) if ch.is_ascii_digit() => {
                    let digit = ch.to_digit(10).unwrap_or(0);
                    value = value.saturating_mul(10).saturating_add(digit);
                    cursor += 1;
                }
                _ => return (u16::try_from(value).unwrap_or(u16::MAX), cursor - at),
            }
        }
    }

    let (value, count) = digits(at);
    (u16::try_from(value).unwrap_or(u16::MAX), count)
}

/// Read `$C[...]`. An empty bracket clears the colour.
fn colour_argument(chars: &[char], at: usize) -> Option<(Option<Rgb>, usize)> {
    if chars.get(at) != Some(&'[') {
        return None;
    }
    let rest = &chars[at + 1..];
    let end = rest.iter().position(|ch| *ch == ']')?;
    let bytes: Vec<u8> = rest[..end].iter().map(|ch| *ch as u8).collect();
    let colour = if end == 0 { None } else { Some(Rgb::parse(&bytes)?) };
    Some((colour, end + 2))
}

/// Read `$C(r,g,b)` decimal channels.
fn colour_triplet_argument(chars: &[char], at: usize) -> Option<(Option<Rgb>, usize)> {
    if chars.get(at) != Some(&'(') {
        return None;
    }
    let mut cursor = at + 1;
    let mut channels = [0u8; 3];
    for (index, channel) in channels.iter_mut().enumerate() {
        let start = cursor;
        let mut value = 0u16;
        while let Some(digit) = chars.get(cursor).and_then(|ch| ch.to_digit(10)) {
            value = value.saturating_mul(10).saturating_add(digit as u16);
            if value > 255 {
                return None;
            }
            cursor += 1;
        }
        if cursor == start {
            return None;
        }
        *channel = value as u8;
        match chars.get(cursor) {
            Some(',') if index < 2 => cursor += 1,
            Some(')') if index == 2 => cursor += 1,
            _ => return None,
        }
    }
    Some((
        Some(Rgb {
            red: channels[0],
            green: channels[1],
            blue: channels[2],
        }),
        cursor - at,
    ))
}

/// Read a `$[ ... $]` span starting at `at` and return the position after it.
fn span(chars: &[char], at: usize, style: Style, document: &mut Document) -> usize {
    let rest = &chars[at + 2..];
    let Some(end) = find_span_end(rest) else {
        note_unsupported(document, '[');
        push_literal(document, &chars[at..(at + 2).min(chars.len())], style);
        return at + 2;
    };
    let content: String = rest[..end].iter().collect();
    let after = at + 2 + end + 2;

    let (content, style) = match content.strip_prefix("$b") {
        Some(rest) => {
            document.bolds += 1;
            (rest.to_string(), Style { bold: true, ..style })
        }
        None => (content, style),
    };

    if let Some((base, annotation)) = content.split_once("$/") {
        let annotation = strip_emphasis(annotation);
        let base: String = base.chars().filter(|ch| *ch != '\n').collect();
        if base.is_empty() {
            // Nothing to annotate: only the count is kept.
            document.rubies += 1;
            return after;
        }
        // A ruby unit stays one token so wrapping never splits it.
        document.rubies += 1;
        document.tokens.push(Token::Ruby {
            base,
            ruby: annotation,
            style,
        });
        return after;
    }

    for ch in content.chars() {
        match ch {
            '\n' => document.tokens.push(Token::Break),
            _ => document.tokens.push(Token::Char { ch, style }),
        }
    }
    after
}

/// Drop the `$A<digits>` head of a ruby annotation. The head marks how the
/// annotation is drawn; its exact meaning is not established (§4.16).
fn strip_emphasis(annotation: &str) -> String {
    let Some(rest) = annotation.strip_prefix("$A") else {
        return annotation.to_string();
    };
    rest.trim_start_matches(|ch: char| ch.is_ascii_digit()).to_string()
}

fn find_span_end(chars: &[char]) -> Option<usize> {
    (0..chars.len().saturating_sub(1)).find(|index| {
        chars[*index] == '$' && chars[*index + 1] == ']'
    })
}

fn note_unsupported(document: &mut Document, tag: char) {
    *document.unsupported.entry(tag).or_insert(0) += 1;
}

/// Skip an operand that follows a tag head: bare digits, a parenthesised list,
/// or a brace block. Returns the position after it.
fn skip_argument(chars: &[char], at: usize) -> usize {
    let mut cursor = at;
    while chars.get(cursor).is_some_and(char::is_ascii_digit) {
        cursor += 1;
    }
    let close = match chars.get(cursor) {
        Some('(') => ')',
        Some('{') => '}',
        _ => return cursor,
    };
    cursor += 1;
    loop {
        match chars.get(cursor) {
            Some(ch) if *ch == close => return cursor + 1,
            Some(_) => cursor += 1,
            None => return cursor,
        }
    }
}

fn push_literal(document: &mut Document, chars: &[char], style: Style) {
    for ch in chars {
        document.tokens.push(Token::Char { ch: *ch, style });
    }
}

/// One glyph placed on a line.
#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
    /// Ordinal of the character in the document; the host compares it with
    /// [`TextFeed::revealed`].
    pub index: usize,
    pub ch: char,
    pub x: u16,
    pub width: u16,
    pub style: Style,
    /// Ruby annotation attached to this glyph, when the span started here.
    pub ruby: Option<PlacedRuby>,
}

/// One piece of a ruby annotation, positioned relative to its unit start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacedRubySegment {
    pub text: String,
    /// Offset from the start of the ruby unit, in pixels.
    pub x: i32,
    pub width: u16,
}

/// A ruby annotation laid over one base span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacedRuby {
    pub text: String,
    pub x: u16,
    pub width: u16,
    /// Pieces to paint above the base. An annotation with one piece per base
    /// character carries one segment per character; otherwise it has a single
    /// segment centred over the whole base.
    pub segments: Vec<PlacedRubySegment>,
}

/// One wrapped line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Line {
    pub glyphs: Vec<Placed>,
    /// Width the line occupies, including ruby overhang.
    pub width: u16,
}

/// A wrapped message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    pub lines: Vec<Line>,
    /// Baseline-to-baseline distance at the wrapped em size.
    pub line_height: u16,
    /// Printable characters, matching [`Document::characters`].
    pub characters: usize,
    /// Character offsets at which the message pauses.
    pub pauses: Vec<usize>,
    /// Characters outside the BMP, which the metrics tables do not cover.
    pub missing: usize,
}

impl Layout {
    /// Every placed glyph in reading order.
    pub fn glyphs(&self) -> impl Iterator<Item = &Placed> {
        self.lines.iter().flat_map(|line| line.glyphs.iter())
    }

    /// Height of the whole block in pixels.
    ///
    /// Matches A `0x140207C80`: no lines gives zero; otherwise the line
    /// pitches are summed and the recorded final `+2` tail is added.
    pub fn height(&self) -> u32 {
        if self.lines.is_empty() {
            return 0;
        }
        (self.lines.len() as u32)
            .saturating_mul(u32::from(self.line_height))
            .saturating_add(2)
    }
}

/// One line's vertical contributions from the recorded text line record.
///
/// Offsets follow A `0x140207C80`: `pitch` is `i16[line+8]`, `extra` is the
/// signed byte at `+36`, `previous_extra` is the signed byte at `+35`, and
/// `full_extra` selects the full `+36` value rather than its `/2` branch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineVerticalMetrics {
    pub pitch: i16,
    pub extra: i8,
    pub previous_extra: i8,
    pub full_extra: bool,
}

/// Block height following A `0x140207C80`.
///
/// Each line contributes its recorded pitch plus the extra value (whole or
/// halved) plus the previous line's `+35` byte; the block adds a final `+2`.
/// `max_lines` mirrors the `+0x3C` cap and truncates before summing.
pub fn line_block_height(lines: &[LineVerticalMetrics], max_lines: Option<usize>) -> u32 {
    let count = max_lines.map_or(lines.len(), |max| lines.len().min(max));
    if count == 0 {
        return 0;
    }
    let mut previous: i32 = 0;
    let mut total: i32 = 0;
    for line in &lines[..count] {
        let extra = if line.full_extra {
            i32::from(line.extra)
        } else {
            i32::from(line.extra) / 2
        };
        total = total
            .saturating_add(previous)
            .saturating_add(i32::from(line.pitch))
            .saturating_add(extra);
        previous = i32::from(line.previous_extra);
    }
    u32::try_from(total.saturating_add(2).max(0)).unwrap_or(u32::MAX)
}

/// Inner padding of a text box in whole pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BoxPadding {
    pub left: u16,
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
}

/// Placement of content fitted inside a padded box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FittedBox {
    /// Content width after any proportional shrink.
    pub width: u16,
    /// Content height after any proportional shrink.
    pub height: u16,
    /// Distance from the outer box's left edge to the content's left edge.
    pub x: i32,
    /// Distance from the outer box's top edge to the content's top edge.
    pub y: i32,
}

/// Fit a content rectangle into a padded box following the recorded
/// alignment rule (`0x1402D5E00`).
///
/// Padding is subtracted from each side. Horizontal alignment is `0` for
/// centre, `1` for right and any other value for left; vertical alignment is
/// `0` for centre, `1` for bottom and any other value for top. When the
/// content is wider than the area left inside the padding, both dimensions
/// are scaled down proportionally so the content fills the inner width.
/// Integer division truncates toward zero.
pub fn fit_box(
    content_width: u16,
    content_height: u16,
    box_width: u16,
    box_height: u16,
    padding: BoxPadding,
    horizontal_align: i32,
    vertical_align: i32,
) -> FittedBox {
    let inner_width = box_width
        .saturating_sub(padding.left)
        .saturating_sub(padding.right);
    let inner_height = box_height
        .saturating_sub(padding.top)
        .saturating_sub(padding.bottom);

    let (width, height) = if content_width > inner_width {
        let scaled_height = (u32::from(content_height) * u32::from(inner_width)
            / u32::from(content_width)) as u16;
        (inner_width, scaled_height)
    } else {
        (content_width, content_height)
    };

    let inner_left = i32::from(padding.left);
    let inner_top = i32::from(padding.top);
    let inner_width = i32::from(inner_width);
    let inner_height = i32::from(inner_height);
    let width_i = i32::from(width);
    let height_i = i32::from(height);

    let x = match horizontal_align {
        0 => inner_left + (inner_width - width_i) / 2,
        1 => inner_left + (inner_width - width_i),
        _ => inner_left,
    };
    let y = match vertical_align {
        0 => inner_top + (inner_height - height_i) / 2,
        1 => inner_top + (inner_height - height_i),
        _ => inner_top,
    };

    FittedBox {
        width,
        height,
        x,
        y,
    }
}

/// Wrap a document at the metrics table's own em size.
pub fn wrap(document: &Document, metrics: &MetricsTable, width: u16) -> Layout {
    wrap_at(document, metrics, width, metrics.size())
}

/// Wrap a document at an arbitrary em size, scaling the advances linearly.
///
/// Keep a Latin word together at a breakable space if it fits a new line.
/// Otherwise a glyph moves to the next line when it would pass `width`.
/// A ruby unit is never split. Opening punctuation at the start
/// of a line and closing/trailing punctuation at the end lose half an em per
/// the recorded width rule (`0x14018A090`). Ruby annotations are measured at
/// the base size here; callers that paint ruby with a smaller face should use
/// [`wrap_with_ruby_at`].
pub fn wrap_at(document: &Document, metrics: &MetricsTable, width: u16, size: u16) -> Layout {
    wrap_with_ruby_at(document, metrics, width, size, Some(size))
}

/// Wrap a document while measuring ruby annotations at `ruby_size`.
///
/// `ruby_size` is `None` when no ruby face could be loaded: the annotation is
/// then not painted, so it reserves no width either. An annotation whose
/// underscore-separated pieces match the base character count is centred piece
/// by piece over its base character; otherwise the whole annotation is centred
/// over the base span. When ruby is present, the line pitch also includes the
/// smaller ruby pitch so annotations on following lines stay clear of the
/// line above.
pub fn wrap_with_ruby_at(
    document: &Document,
    metrics: &MetricsTable,
    width: u16,
    size: u16,
    ruby_size: Option<u16>,
) -> Layout {
    wrap_inline(document,metrics,width,size,ruby_size,|_|None)
}

pub(crate) fn wrap_inline<'a>(
    document:&Document,metrics:&'a MetricsTable,width:u16,size:u16,ruby_size:Option<u16>,
    face:impl Fn(u16)->Option<&'a MetricsTable>,
)->Layout{
    let size = if size == 0 { metrics.size() } else { size };
    let ruby_size = ruby_size.map(|value| if value == 0 { size } else { value });
    let mut line_height = metrics.line_height_at(size);
    if document.rubies > 0
        && let Some(ruby_size) = ruby_size
        && ruby_size < size
    {
        line_height = line_height.saturating_add(metrics.line_height_at(ruby_size));
    }
    let mut layout = Layout {
        line_height,
        characters: document.characters(),
        pauses: document.pauses(),
        missing: 0,
        lines: Vec::new(),
    };

    let mut line = Line::default();
    let mut x = 0u16;
    let mut index = 0usize;

    for (at,token) in document.tokens.iter().enumerate() {
        match token {
            Token::Break => {
                finish_line(&mut line, size);
                layout.lines.push(std::mem::take(&mut line));
                x = 0;
            }
            Token::Pause | Token::Size(_) | Token::Variable(_) => {}
            Token::Char { ch, style } => {
                if *ch==' ' && !line.glyphs.is_empty() {
                    let mut run=0u32;
                    let mut word=false;
                    for next in &document.tokens[at..] {
                        match next {
                            Token::Size(_)=>continue,
                            Token::Char{ch,style} if (*ch==' ' && !word)
                                || ch.is_ascii_graphic() || matches!(*ch,'\u{00c0}'..='\u{024f}'|'’'|'“'|'”'|'❝'|'❞'|'…'|'﹣')=>{
                                let face=style.size.and_then(&face);
                                let em=face.map(MetricsTable::size).or(style.size).unwrap_or(size);
                                run+=u32::from(face.unwrap_or(metrics).width_at(*ch as u32,em).unwrap_or(em));
                                word |= *ch!=' ';
                                if run>u32::from(width){break}
                            }
                            _=>break
                        }
                    }
                    if word && u32::from(x)+run>u32::from(width) {
                        finish_line(&mut line,size);
                        layout.lines.push(std::mem::take(&mut line));
                        x=0;
                        // The delimiter still consumes a reveal index. It
                        // must not indent the new line or offset a pause.
                        index+=1;
                        continue;
                    }
                }
                let variant=style.size.and_then(&face);
                let size=variant.map(MetricsTable::size).or(style.size).unwrap_or(size);
                let metrics=variant.unwrap_or(metrics);
                layout.line_height=layout.line_height.max(metrics.line_height_at(size));
                let mut advance = advance(metrics, *ch, size, &mut layout.missing);
                let opens = punctuation_class(*ch as u32) == 6;
                let wraps = !line.glyphs.is_empty() && x.saturating_add(advance) > width;
                if opens && (line.glyphs.is_empty() || wraps) {
                    advance = advance.saturating_sub(size / 2);
                }
                place(
                    &mut layout,
                    &mut line,
                    &mut x,
                    width,
                    Placed {
                        index,
                        ch: *ch,
                        x: 0,
                        width: advance,
                        style: *style,
                        ruby: None,
                    },
                );
                index += 1;
            }
            Token::Ruby { base, ruby, style } => {
                let variant=style.size.and_then(&face);
                let size=variant.map(MetricsTable::size).or(style.size).unwrap_or(size);
                let metrics=variant.unwrap_or(metrics);
                layout.line_height=layout.line_height.max(metrics.line_height_at(size)
                    .saturating_add(ruby_size.filter(|n|*n<size).map_or(0,|n|metrics.line_height_at(n))));
                let base_chars: Vec<char> = base.chars().collect();
                let base_advances: Vec<u16> = base_chars
                    .iter()
                    .map(|ch| advance(metrics, *ch, size, &mut layout.missing))
                    .collect();
                let base_width = base_advances
                    .iter()
                    .fold(0u16, |sum, value| sum.saturating_add(*value));
                let pieces = ruby_segments(ruby, base_chars.len());
                let piece_widths: Vec<u16> = pieces
                    .iter()
                    .map(|piece| match ruby_size {
                        Some(ruby_size) => piece.chars().fold(0u16, |sum, ch| {
                            sum.saturating_add(advance(metrics, ch, ruby_size, &mut layout.missing))
                        }),
                        None => 0,
                    })
                    .collect();
                let ruby_width = piece_widths
                    .iter()
                    .fold(0u16, |sum, value| sum.saturating_add(*value));
                // The annotation may be wider than its base; the unit takes the
                // wider of the two so neither overhangs the next unit.
                let unit = base_width.max(ruby_width);

                if !line.glyphs.is_empty() && x.saturating_add(unit) > width {
                    finish_line(&mut line, size);
                    layout.lines.push(std::mem::take(&mut line));
                    x = 0;
                }

                let start = x;
                let base_offset = unit.saturating_sub(base_width) / 2;
                let mut segments = Vec::new();
                if pieces.len() == base_chars.len() && pieces.len() > 1 {
                    let mut cursor = base_offset;
                    for (piece, piece_width) in pieces.iter().zip(piece_widths.iter()) {
                        let slot = base_advances.get(segments.len()).copied().unwrap_or(0);
                        let offset = i32::from(cursor)
                            + (i32::from(slot) - i32::from(*piece_width)) / 2;
                        segments.push(PlacedRubySegment {
                            text: piece.clone(),
                            x: offset,
                            width: *piece_width,
                        });
                        cursor = cursor.saturating_add(slot);
                    }
                } else if let (Some(piece), Some(piece_width)) =
                    (pieces.first(), piece_widths.first())
                {
                    let offset = i32::from(base_offset)
                        + (i32::from(base_width) - i32::from(*piece_width)) / 2;
                    segments.push(PlacedRubySegment {
                        text: piece.clone(),
                        x: offset,
                        width: *piece_width,
                    });
                }

                let mut inner = 0u16;
                for (position, ch) in base_chars.iter().enumerate() {
                    let advance = base_advances[position];
                    let ruby = (position == 0).then(|| PlacedRuby {
                        text: ruby.clone(),
                        x: start,
                        width: unit,
                        segments: segments.clone(),
                    });
                    line.glyphs.push(Placed {
                        index,
                        ch: *ch,
                        x: start.saturating_add(base_offset).saturating_add(inner),
                        width: advance,
                        style: *style,
                        ruby,
                    });
                    inner = inner.saturating_add(advance);
                    index += 1;
                }
                x = start.saturating_add(unit);
                line.width = x;
            }
        }
    }
    finish_line(&mut line, size);
    layout.lines.push(line);
    while layout
        .lines
        .last()
        .is_some_and(|line| line.glyphs.is_empty())
    {
        layout.lines.pop();
    }
    layout
}

fn finish_line(line: &mut Line, size: u16) {
    let Some(last) = line.glyphs.last_mut() else {
        return;
    };
    if matches!(punctuation_class(last.ch as u32), 7 | 11) {
        let half = last.style.size.unwrap_or(size) / 2;
        last.width = last.width.saturating_sub(half);
        line.width = line.width.saturating_sub(half);
    }
}

fn place(layout: &mut Layout, line: &mut Line, x: &mut u16, width: u16, mut placed: Placed) {
    if !line.glyphs.is_empty() && x.saturating_add(placed.width) > width {
        layout.lines.push(std::mem::take(line));
        *x = 0;
    }
    placed.x = *x;
    *x = x.saturating_add(placed.width);
    line.width = *x;
    line.glyphs.push(placed);
}

fn advance(metrics: &MetricsTable, ch: char, size: u16, missing: &mut usize) -> u16 {
    match metrics.width_at(ch as u32, size) {
        Some(value) => value,
        None => {
            *missing += 1;
            size
        }
    }
}

/// Split a ruby annotation into pieces aligned with the base characters.
///
/// Underscores separate per-character readings in the recorded scripts: 46 of
/// 47 underscore annotations have exactly one piece per base character. The
/// delimiter is layout markup, so it is never shown as text; if the piece count
/// does not match, the reading is kept whole without the delimiters.
fn ruby_segments(ruby: &str, base_count: usize) -> Vec<String> {
    if ruby.contains('_') {
        let parts: Vec<&str> = ruby.split('_').collect();
        if base_count > 1 && parts.len() == base_count {
            return parts.into_iter().map(str::to_string).collect();
        }
        return vec![parts.concat()];
    }
    vec![ruby.to_string()]
}

/// Clock-driven character reveal.
///
/// The feed never reads a clock: the host calls [`TextFeed::tick`] with its own
/// timestamp, so a replay of the same timestamps reveals the same characters.
/// A `$w` pause holds the reveal at its character count until the host calls
/// [`TextFeed::resume`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextFeed {
    total: usize,
    stops: Vec<usize>,
    next_stop: usize,
    revealed: usize,
    started: Option<u64>,
    micros_per_character: u64,
}

impl TextFeed {
    /// A feed for a wrapped document.
    ///
    /// `micros_per_character` is the reveal interval; zero reveals the whole
    /// message on the first tick, which is what a "show instantly" setting
    /// needs.
    pub fn new(layout: &Layout, micros_per_character: u64) -> Self {
        Self {
            total: layout.characters,
            stops: layout.pauses.clone(),
            next_stop: 0,
            revealed: 0,
            started: None,
            micros_per_character,
        }
    }

    /// Change the per-character interval without restarting the reveal.
    pub fn set_micros_per_character(&mut self, micros: u64) {
        self.micros_per_character = micros;
    }

    /// Start the clock at `now_micros`.
    pub fn start(&mut self, now_micros: u64) {
        self.started = Some(now_micros);
        self.revealed = 0;
        self.next_stop = 0;
    }

    /// Advance the reveal to what `now_micros` allows and stop at a pause.
    ///
    /// Returns the number of characters revealed so far.
    pub fn tick(&mut self, now_micros: u64) -> usize {
        let Some(started) = self.started else {
            return self.revealed;
        };
        let elapsed = now_micros.saturating_sub(started);
        // A zero interval is the "show instantly" setting: the first tick
        // reveals the whole message.
        let bound = elapsed
            .checked_div(self.micros_per_character)
            .map_or(self.total, |count| usize::try_from(count).unwrap_or(usize::MAX));
        let limit = self
            .stops
            .get(self.next_stop)
            .copied()
            .unwrap_or(self.total)
            .min(self.total);
        let next = bound.min(limit);
        if next > self.revealed {
            self.revealed = next;
        }
        self.revealed
    }

    pub fn revealed(&self) -> usize {
        self.revealed
    }

    pub fn total(&self) -> usize {
        self.total
    }

    /// Whether the feed is holding at a `$w` pause.
    pub fn paused(&self) -> bool {
        self.next_stop < self.stops.len() && self.revealed >= self.stops[self.next_stop]
    }

    /// Release the current pause and continue from `now_micros` without
    /// replaying the characters already shown.
    pub fn resume(&mut self, now_micros: u64) {
        if !self.paused() {
            return;
        }
        self.next_stop += 1;
        if self.micros_per_character != 0 {
            let shown = u64::try_from(self.revealed).unwrap_or(u64::MAX);
            let offset = shown.saturating_mul(self.micros_per_character);
            self.started = Some(now_micros.saturating_sub(offset));
        }
    }

    /// Shift the reveal timeline forward by a paused interval.
    ///
    /// The next tick continues from the same revealed character instead of
    /// catching up on time the feed was not allowed to advance.
    pub fn delay(&mut self, micros: u64) {
        if let Some(started) = self.started {
            self.started = Some(started.saturating_add(micros));
        }
    }

    /// Reveal everything at once, as fast-forward does.
    pub fn finish(&mut self) {
        self.revealed = self.total;
        self.next_stop = self.stops.len();
    }

    pub fn finished(&self) -> bool {
        self.revealed >= self.total && !self.paused()
    }

    /// Ordinary confirm may reveal the rest of a span. It must not
    /// consume a later explicit pause as a side effect.
    pub fn reveal_span(&mut self) {
        self.revealed=self.stops.get(self.next_stop).copied().unwrap_or(self.total).min(self.total);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn c_triplet_sets_colour() {
        let document = super::parse("$C(10,20,30)x");
        assert_eq!(document.colours, 1);
        assert!(matches!(
            document.tokens.as_slice(),
            [super::Token::Char {
                ch: 'x',
                style: super::Style {
                    color: Some(super::Rgb {
                        red: 10,
                        green: 20,
                        blue: 30,
                    }),
                    ..
                },
            }]
        ));
    }
    use super::*;
    use crate::fixtures::metrics_table;

    fn sample_metrics() -> MetricsTable {
        let bytes = metrics_table(
            16,
            &[[0, 8, 0], [0, 4, 0], [0, 0, 0]],
            &[(u16::from(b'A'), 1), (u16::from(b'B'), 2)],
            &[(u16::from(b'A'), 4 * 256 + 128)],
        );
        MetricsTable::parse(&bytes).expect("fixture follows the recorded layout")
    }

    #[test]
    fn inline_sizes_and_reset_do_not_consume_the_next_digit() {
        let doc=parse("$S(030,1)A$S0002$S028B$S");
        let layout=wrap(&doc,&sample_metrics(),200);
        let glyphs:Vec<_>=layout.glyphs().collect();
        assert_eq!(doc.size_changes,4);
        assert_eq!(layout.characters,3);
        assert_eq!(glyphs[0].style.size,Some(30));
        assert_eq!(glyphs[0].style.size_option,Some(1));
        assert_eq!(glyphs[1].ch,'2');
        assert_eq!(glyphs[1].style.size,None);
        assert_eq!(glyphs[2].style.size,Some(28));
        assert_eq!(layout.line_height,31);
    }

    #[test]
    fn ordinary_reveal_stops_at_each_explicit_pause() {
        let layout=wrap(&parse("A$wB$wA"),&sample_metrics(),500);
        let mut feed=TextFeed::new(&layout,1_000);
        feed.start(0);
        feed.reveal_span();
        assert!(feed.paused() && !feed.finished());
        assert_eq!(feed.revealed(),1);
        feed.resume(2_000);
        feed.reveal_span();
        assert_eq!(feed.revealed(),2);
        feed.finish();
        assert!(feed.finished() && !feed.paused());
    }

    #[test]
    fn latin_break_preserves_reveal_offsets_and_long_words_can_split() {
        let m=sample_metrics();
        let line=wrap(&parse("AB AB"),&m,36);
        assert_eq!(line.characters,5);
        assert_eq!(line.lines.len(),2);
        assert_eq!(line.lines[0].width,21);
        assert_eq!(line.lines[1].glyphs[0].index,3);
        assert_eq!(line.lines[1].glyphs[0].x,0);
        assert_eq!(wrap(&parse("BBBB"),&m,36).lines.len(),2);
    }

    #[test]
    fn wrap_scales_advances_and_line_pitch_with_em_size() {
        let document = parse("AB");
        let metrics = sample_metrics();

        let at_base = wrap_at(&document, &metrics, 100, 16);
        assert_eq!(at_base.lines.len(), 1);
        assert_eq!(at_base.line_height, 17);
        assert_eq!(at_base.lines[0].width, 21);

        let at_30 = wrap_at(&document, &metrics, 100, 30);
        // The recorded metrics tables all carry pitch em + 1; scaling uses a
        // different metrics table in the engine rather than inflating pitch.
        assert_eq!(at_30.line_height, 31);
        assert_eq!(at_30.lines[0].glyphs[0].width, 8);
        assert_eq!(at_30.lines[0].glyphs[1].width, 30);

        let wrapped = wrap_at(&document, &metrics, 20, 30);
        assert_eq!(wrapped.lines.len(), 2);
        assert_eq!(wrapped.lines[1].glyphs[0].ch, 'B');
    }

    #[test]
    fn fit_box_aligns_inside_padding() {
        let padding = BoxPadding {
            left: 2,
            top: 3,
            right: 4,
            bottom: 5,
        };
        assert_eq!(
            fit_box(40, 20, 100, 50, padding, 0, 0),
            FittedBox {
                width: 40,
                height: 20,
                x: 29,
                y: 14,
            }
        );
        assert_eq!(
            fit_box(40, 20, 100, 50, padding, 1, 1),
            FittedBox {
                width: 40,
                height: 20,
                x: 56,
                y: 25,
            }
        );
        let left_top = FittedBox {
            width: 40,
            height: 20,
            x: 2,
            y: 3,
        };
        assert_eq!(fit_box(40, 20, 100, 50, padding, 2, 2), left_top);
        assert_eq!(fit_box(40, 20, 100, 50, padding, -1, -1), left_top);
    }

    #[test]
    fn fit_box_shrinks_wide_content_proportionally() {
        let padding = BoxPadding {
            left: 2,
            top: 4,
            right: 2,
            bottom: 6,
        };
        // Inner area is 100x50; 201 px wide content shrinks to 100 px and its
        // height truncates from 50 * 100 / 201 = 24.87 to 24 px.
        assert_eq!(
            fit_box(201, 50, 104, 60, padding, 0, 0),
            FittedBox {
                width: 100,
                height: 24,
                x: 2,
                y: 17,
            }
        );
    }

    #[test]
    fn line_block_height_follows_recorded_extra_and_tail_rules() {
        let lines = [
            LineVerticalMetrics {
                pitch: 31,
                extra: 10,
                previous_extra: 6,
                full_extra: true,
            },
            LineVerticalMetrics {
                pitch: 31,
                extra: 9,
                previous_extra: 4,
                full_extra: false,
            },
        ];
        // line 1: 31+10; line 2: 6+31+9/2 = 41; final +2 = 84.
        assert_eq!(line_block_height(&lines, None), 84);
        assert_eq!(line_block_height(&lines, Some(1)), 43);
        assert_eq!(line_block_height(&lines, Some(0)), 0);
        assert_eq!(line_block_height(&[], None), 0);
    }

    #[test]
    fn wrapped_layout_height_adds_the_recorded_two_pixel_tail() {
        let document = parse("AB");
        let metrics = sample_metrics();
        let layout = wrap_at(&document, &metrics, 100, 16);
        assert_eq!(layout.lines.len(), 1);
        assert_eq!(layout.height(), u32::from(layout.line_height) + 2);
    }

    #[test]
    fn wrap_applies_first_and_last_punctuation_compression() {
        let document = parse("「AB」");
        let metrics = sample_metrics();
        let layout = wrap_at(&document, &metrics, 200, 16);
        assert_eq!(layout.lines.len(), 1);
        let glyphs = &layout.lines[0].glyphs;
        assert_eq!(glyphs[0].width, 0, "opening bracket loses half an em");
        assert_eq!(glyphs[3].width, 0, "closing bracket loses half an em");
        assert_eq!(layout.lines[0].width, glyphs[1].width + glyphs[2].width);
    }

    #[test]
    fn fit_box_saturates_padding_to_an_empty_inner_area() {
        let padding = BoxPadding {
            left: 30,
            top: 10,
            right: 30,
            bottom: 10,
        };
        assert_eq!(
            fit_box(10, 5, 40, 12, padding, 1, 1),
            FittedBox {
                width: 0,
                height: 0,
                x: 30,
                y: 10,
            }
        );
    }
}



