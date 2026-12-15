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

use crate::font::metrics::MetricsTable;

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
    /// A sound cue (`$S`); the identifier is the observed numeric argument, or
    /// zero when the tag carried none. This layer only records it.
    Sound(u16),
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
    /// Sound cues seen.
    pub sounds: usize,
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
                Token::Break | Token::Sound(_) | Token::Variable(_) => {}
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
                let (id, consumed) = sound_argument(&chars, at + 2);
                document.sounds += 1;
                document.tokens.push(Token::Sound(id));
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
                if let Some((colour, consumed)) = colour_argument(&chars, at + 2) {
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
fn sound_argument(chars: &[char], at: usize) -> (u16, usize) {
    let digits = |from: usize| -> (u32, usize) {
        let mut value = 0u32;
        let mut count = 0usize;
        while let Some(digit) = chars.get(from + count).and_then(|ch| ch.to_digit(10)) {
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

/// A ruby annotation laid over one base span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacedRuby {
    pub text: String,
    pub x: u16,
    pub width: u16,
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
    pub fn height(&self) -> u32 {
        self.lines.len() as u32 * u32::from(self.line_height)
    }
}

/// Wrap a document at the metrics table's own em size.
pub fn wrap(document: &Document, metrics: &MetricsTable, width: u16) -> Layout {
    wrap_at(document, metrics, width, metrics.size())
}

/// Wrap a document at an arbitrary em size, scaling the advances linearly.
///
/// Breaking is greedy: a glyph moves to the next line when it would pass
/// `width`, and a ruby unit is never split. The reference work carries no
/// record of the engine's own rules for punctuation, so none are invented.
pub fn wrap_at(document: &Document, metrics: &MetricsTable, width: u16, size: u16) -> Layout {
    let size = if size == 0 { metrics.size() } else { size };
    let mut layout = Layout {
        line_height: metrics.line_height_at(size),
        characters: document.characters(),
        pauses: document.pauses(),
        missing: 0,
        lines: Vec::new(),
    };

    let mut line = Line::default();
    let mut x = 0u16;
    let mut index = 0usize;

    for token in &document.tokens {
        match token {
            Token::Break => {
                layout.lines.push(std::mem::take(&mut line));
                x = 0;
            }
            Token::Pause | Token::Sound(_) | Token::Variable(_) => {}
            Token::Char { ch, style } => {
                let advance = advance(metrics, *ch, size, &mut layout.missing);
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
                let base_width = base
                    .chars()
                    .map(|ch| advance(metrics, ch, size, &mut layout.missing))
                    .fold(0u16, |sum, value| sum.saturating_add(value));
                let ruby_width = ruby
                    .chars()
                    .map(|ch| advance(metrics, ch, size, &mut layout.missing))
                    .fold(0u16, |sum, value| sum.saturating_add(value));
                // The annotation may be wider than its base; the unit takes the
                // wider of the two so neither overhangs the next unit.
                let unit = base_width.max(ruby_width);

                if !line.glyphs.is_empty() && x.saturating_add(unit) > width {
                    layout.lines.push(std::mem::take(&mut line));
                    x = 0;
                }

                let start = x;
                let mut inner = 0u16;
                for (position, ch) in base.chars().enumerate() {
                    let advance = advance(metrics, ch, size, &mut layout.missing);
                    let ruby = (position == 0).then(|| PlacedRuby {
                        text: ruby.clone(),
                        x: start,
                        width: unit,
                    });
                    line.glyphs.push(Placed {
                        index,
                        ch,
                        x: start.saturating_add(inner),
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

    /// Reveal everything at once, as fast-forward does.
    pub fn finish(&mut self) {
        self.revealed = self.total;
        self.next_stop = self.stops.len();
    }

    pub fn finished(&self) -> bool {
        self.revealed >= self.total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::metrics_table;

    /// Record 0 advances 8 px (also the fallback), record 1 advances 16 px.
    fn metrics() -> MetricsTable {
        let bytes = metrics_table(
            16,
            &[[0, 8, 0], [0, 16, 0]],
            &[(u32::from('A') as u16, 0), (0x3042, 1)],
            &[],
        );
        MetricsTable::parse(&bytes).expect("fixture follows the recorded layout")
    }

    fn text_of(document: &Document) -> String {
        document
            .tokens
            .iter()
            .map(|token| match token {
                Token::Char { ch, .. } => ch.to_string(),
                Token::Ruby { base, .. } => base.clone(),
                Token::Break => "\n".to_string(),
                Token::Pause => "|".to_string(),
                Token::Sound(_) | Token::Variable(_) => String::new(),
            })
            .collect()
    }

    fn line_text(line: &Line) -> String {
        line.glyphs.iter().map(|glyph| glyph.ch).collect()
    }

    #[test]
    fn line_break_uses_metric_widths() {
        let table = metrics();
        let document = parse("AAAAAAAA");
        let layout = wrap(&document, &table, 40);

        let lines: Vec<String> = layout.lines.iter().map(line_text).collect();
        assert_eq!(lines, vec!["AAAAA".to_string(), "AAA".to_string()]);

        // A full-width glyph needs two 8 px cells, so it no longer fits after
        // four narrow ones.
        let document = parse("AAAA\u{3042}\u{3042}");
        let layout = wrap(&document, &table, 40);
        let lines: Vec<String> = layout.lines.iter().map(line_text).collect();
        assert_eq!(lines, vec!["AAAA".to_string(), "\u{3042}\u{3042}".to_string()]);
        assert!(layout.lines[0].width <= 40);
    }

    #[test]
    fn ruby_unit_is_never_split() {
        let table = metrics();
        let document = parse("$[\u{3042}\u{3042}$/\u{3042}\u{3042}\u{3042}$]");
        assert_eq!(document.rubies, 1);

        // The annotation is wider than the base, so the unit takes 48 px.
        let layout = wrap(&document, &table, 40);
        assert_eq!(layout.lines.len(), 1, "an over-wide unit takes its own line");
        let first = &layout.lines[0].glyphs[0];
        assert_eq!(first.ruby.as_ref().map(|ruby| ruby.width), Some(48));
        assert_eq!(layout.lines[0].glyphs.len(), 2, "the base keeps two glyphs");
        assert_eq!(layout.lines[0].width, 48);
    }

    #[test]
    fn text_feed_is_clock_driven() {
        let table = metrics();
        let document = parse("ABCDE");
        let layout = wrap(&document, &table, 100);
        let mut feed = TextFeed::new(&layout, 40_000);

        assert_eq!(feed.tick(1_000), 0, "a feed that has not started reveals nothing");
        feed.start(1_000);
        assert_eq!(feed.tick(1_000), 0);
        assert_eq!(feed.tick(1_000 + 39_999), 0);
        assert_eq!(feed.tick(1_000 + 80_000), 2);
        assert_eq!(feed.tick(1_000 + 200_000), 5);
        assert!(feed.finished());
        assert!(!feed.paused());
    }

    #[test]
    fn pause_holds_the_feed_until_resumed() {
        let table = metrics();
        let document = parse("AB$wCD");
        let layout = wrap(&document, &table, 100);
        assert_eq!(layout.pauses, vec![2]);

        let mut feed = TextFeed::new(&layout, 10_000);
        feed.start(0);
        assert_eq!(feed.tick(1_000_000), 2);
        assert!(feed.paused());
        assert!(!feed.finished());

        feed.resume(1_000_000);
        assert_eq!(feed.tick(1_000_000 + 20_000), 4);
        assert!(feed.finished());
    }

    #[test]
    fn instant_feed_reveals_everything() {
        let table = metrics();
        let document = parse("AB\u{3042}");
        let layout = wrap(&document, &table, 100);
        let mut feed = TextFeed::new(&layout, 0);
        feed.start(5);
        assert_eq!(feed.tick(5), 3);
        assert!(feed.finished());
    }

    #[test]
    fn tags_are_parsed_without_losing_text() {
        let document = parse("@\u{4eba}\u{7269}@$C[ff0000]\u{3042}$C[]\u{3044}");
        assert_eq!(document.speaker.as_deref(), Some("\u{4eba}\u{7269}"));
        assert_eq!(text_of(&document), "\u{3042}\u{3044}");
        assert_eq!(document.colours, 2);

        let first = document
            .tokens
            .iter()
            .find(|token| matches!(token, Token::Char { .. }))
            .expect("the text carries characters");
        let Token::Char { style, .. } = first else {
            unreachable!()
        };
        assert_eq!(
            style.color,
            Some(Rgb {
                red: 0xff,
                green: 0,
                blue: 0
            })
        );

        let document = parse("$[$b\u{3042}$]");
        let Token::Char { style, .. } = &document.tokens[0] else {
            panic!(
                "a `$[$b..$]` span keeps its text as bold characters, got {:?}",
                document.tokens
            );
        };
        assert!(style.bold, "the `$b` head marks the span bold");
        assert_eq!(document.bolds, 1);

        let document = parse("$[\u{6f22}$/$A4\u{3042}$]");
        let Token::Ruby { base, ruby, .. } = &document.tokens[0] else {
            panic!("no ruby token");
        };
        assert_eq!((base.as_str(), ruby.as_str()), ("\u{6f22}", "\u{3042}"));
    }

    #[test]
    fn unknown_tags_keep_their_text_and_are_counted() {
        let document = parse("$Z\u{3042}");
        assert_eq!(text_of(&document), "$Z\u{3042}");
        assert_eq!(document.unsupported.get(&'Z'), Some(&1));

        let document = parse("$I0{1}\u{3042}");
        assert_eq!(document.unsupported.get(&'I'), Some(&1));
        assert_eq!(
            text_of(&document),
            "\u{3042}",
            "an understood tag prefix is markup, not text"
        );

        let document = parse("a$A(2)b");
        assert_eq!(text_of(&document), "ab");
        assert_eq!(document.unsupported.get(&'A'), Some(&1));
    }

    #[test]
    fn variable_tags_are_counted_and_take_no_space() {
        let table = metrics();
        let document = parse("$C[ffff00]$(101)$C[]");
        assert_eq!(document.variables, 1);
        assert_eq!(document.characters(), 0);
        let layout = wrap(&document, &table, 40);
        assert!(layout.lines.is_empty());
        assert!(
            document
                .tokens
                .iter()
                .any(|token| token == &Token::Variable(101)),
            "the tag keeps its identifier: {:?}",
            document.tokens
        );
    }

    #[test]
    fn sound_arguments_are_read_both_ways() {
        let document = parse("$S(044,1)\u{3042}$S060");
        assert_eq!(document.sounds, 2);
        let sounds: Vec<u16> = document
            .tokens
            .iter()
            .filter_map(|token| match token {
                Token::Sound(id) => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(sounds, vec![44, 60]);
        assert_eq!(document.characters(), 1);
    }

    #[test]
    fn trailing_break_does_not_add_an_empty_line() {
        let table = metrics();
        let document = parse("A$d");
        let layout = wrap(&document, &table, 100);
        assert_eq!(layout.lines.len(), 1);
        assert_eq!(layout.height(), u32::from(layout.line_height));
    }
}
