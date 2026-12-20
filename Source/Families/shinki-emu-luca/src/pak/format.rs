//! Entry format classification from the first bytes.

/// Formats the probe reports. The set is fixed so downstream counters can
/// compare totals across runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryFormat {
    Cz0,
    Cz1,
    Cz2,
    Cz3,
    Cz4,
    Ogg,
    Mvt,
    Riff,
    Script,
    Unknown,
}

impl EntryFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cz0 => "cz0",
            Self::Cz1 => "cz1",
            Self::Cz2 => "cz2",
            Self::Cz3 => "cz3",
            Self::Cz4 => "cz4",
            Self::Ogg => "ogg",
            Self::Mvt => "mvt",
            Self::Riff => "riff",
            Self::Script => "script",
            Self::Unknown => "unknown",
        }
    }

    /// Classify from magic only; `None` means the bytes need the full record.
    pub fn from_magic(head: &[u8]) -> Option<Self> {
        if head.starts_with(b"CZ0\0") {
            Some(Self::Cz0)
        } else if head.starts_with(b"CZ1\0") {
            Some(Self::Cz1)
        } else if head.starts_with(b"CZ2\0") {
            Some(Self::Cz2)
        } else if head.starts_with(b"CZ3\0") {
            Some(Self::Cz3)
        } else if head.starts_with(b"CZ4\0") {
            Some(Self::Cz4)
        } else if head.starts_with(b"OggS") || head.starts_with(b"OGGP") {
            Some(Self::Ogg)
        } else if head.starts_with(b"MVT\0") {
            Some(Self::Mvt)
        } else if head.starts_with(b"RIFF") {
            Some(Self::Riff)
        } else {
            None
        }
    }

    /// Classify an entry from its full bytes and its recorded length.
    ///
    /// Images, audio and video carry a magic. Scripts have none, so they are
    /// recognised by walking the instruction chain to the exact end of the
    /// entry; a metric table that merely starts with a plausible `u16` fails
    /// that walk. Anything else stays `Unknown` instead of being guessed.
    pub fn classify(bytes: &[u8], length: u32) -> Self {
        if let Some(format) = Self::from_magic(bytes) {
            return format;
        }
        if looks_like_script(bytes, length) {
            Self::Script
        } else {
            Self::Unknown
        }
    }
}

/// Walk `u16 len` instructions from offset zero and require the chain to end
/// exactly at the entry length.
pub fn looks_like_script(bytes: &[u8], length: u32) -> bool {
    let len = length as usize;
    if len < 4 || bytes.len() < len {
        return false;
    }
    let body = &bytes[..len];
    let mut at = 0usize;
    while at < len {
        if len - at < 4 {
            return false;
        }
        let step = usize::from(u16::from_le_bytes([body[at], body[at + 1]]));
        if step < 4 || step > len - at {
            return false;
        }
        let next = at + step;
        if next == len {
            return true;
        }
        let aligned = (next + 1) & !1;
        if aligned > len {
            return false;
        }
        at = aligned;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_classifier_covers_all_versions() {
        let cases: [(EntryFormat, &[u8]); 5] = [
            (EntryFormat::Cz0, b"CZ0\0"),
            (EntryFormat::Cz1, b"CZ1\0"),
            (EntryFormat::Cz2, b"CZ2\0"),
            (EntryFormat::Cz3, b"CZ3\0"),
            (EntryFormat::Cz4, b"CZ4\0"),
        ];
        for (format, head) in cases {
            assert_eq!(EntryFormat::from_magic(head), Some(format));
            assert_eq!(EntryFormat::classify(head, 64), format);
            assert!(!format.as_str().is_empty());
        }

        assert_eq!(
            EntryFormat::from_magic(b"OggS\x00\x02"),
            Some(EntryFormat::Ogg)
        );
        // Both a bare stream and the wrapped container are audio entries; the
        // wrapper magic alone is enough at the four-byte classification site.
        for head in [b"OGGP".as_slice(), b"OGGPAK\0".as_slice()] {
            assert_eq!(EntryFormat::from_magic(head), Some(EntryFormat::Ogg));
            assert_eq!(EntryFormat::classify(head, 15), EntryFormat::Ogg);
        }
        assert_eq!(EntryFormat::from_magic(b"MVT\0"), Some(EntryFormat::Mvt));
        assert_eq!(
            EntryFormat::from_magic(b"RIFF\x00\x00"),
            Some(EntryFormat::Riff)
        );

        // One six-byte instruction whose length counts its own header.
        assert_eq!(
            EntryFormat::classify(&[6, 0, 36, 1, 0, 0], 6),
            EntryFormat::Script
        );
        // Two instructions, the first padded to an even offset.
        assert_eq!(
            EntryFormat::classify(&[5, 0, 36, 1, 7, 0, 4, 0, 0, 0], 10),
            EntryFormat::Script
        );
        // A length below the header, or a chain that overruns the entry.
        assert_eq!(
            EntryFormat::classify(&[3, 0, 36, 1], 8),
            EntryFormat::Unknown
        );
        assert_eq!(
            EntryFormat::classify(&[8, 0, 36, 1], 6),
            EntryFormat::Unknown
        );
        assert_eq!(EntryFormat::classify(b"", 0), EntryFormat::Unknown);
        // A chain that stops before the recorded end is not a script.
        assert_eq!(
            EntryFormat::classify(&[6, 0, 36, 1, 0, 0, 0, 0], 8),
            EntryFormat::Unknown
        );
    }
}
