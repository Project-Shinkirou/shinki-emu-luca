//! Presentation task declarations. Image ids and the association between
//! task names and resources live in the executable-scoped profile.
use crate::error::LucaError;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Plane {
    pub word: u16,
    pub source: Option<[u16; 4]>,
    pub origin: [i16; 2],
    pub size: [u16; 2],
    pub end: Option<[i16; 2]>,
    /// Optional opacity and position channels from the active task's table.
    pub opacity: Option<String>,
    pub motion: Option<[String; 2]>,
    pub fade: Option<[u8; 2]>,
    #[serde(default)]
    pub duration_ms: u32,
}

impl Plane {
    fn valid(&self) -> bool {
        self.word != 0
            && self.size.iter().all(|v| (1..=8192).contains(v))
            && self.source.is_none_or(|[_, _, w, h]| w != 0 && h != 0)
            && if self.end.is_some() || self.fade.is_some() {
                (1..=120_000).contains(&self.duration_ms)
            } else {
                self.duration_ms == 0
            }
    }
}

/// A start or a change replaces just this task's planes. Empty lists close
/// the previous frame. Compare the entire operand tuple before consuming it.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Frame {
    pub args: Vec<i16>,
    pub planes: Vec<Plane>,
}

impl Frame {
    pub(crate) fn accepts(&self, body: &[u8]) -> bool {
        let (fields, tail) = body.as_chunks::<2>();
        tail.is_empty()
            && fields
                .iter()
                .map(|v| i16::from_le_bytes(*v))
                .eq(self.args.iter().copied())
    }
}

/// Effects that operate on an existing engine surface. Task numbers are
/// resolved by name in the current package, never by a script position.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Display {
    PartSequence {
        layer: u16,
        source: u16,
        frames: Vec<u16>,
        hz: u16,
    },
    BackgroundTracking {
        group: u8,
    },
    Emitter {
        model: crate::scene::ambient::Emitter,
    },
    Camera {
        model: crate::scene::ambient::Camera,
    },
    LayerSequence {
        word: u16,
        group: u16,
        blend: u8,
    },
    Subtitle {
        plane: i32,
        starts: Vec<i32>,
        stops: Vec<i32>,
        baseline: u16,
    },
}
impl Display {
    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::PartSequence {
                source, frames, hz, ..
            } => {
                *source != 0
                    && (1..=120).contains(hz)
                    && (2..=256).contains(&frames.len())
                    && frames.first() == Some(source)
                    && !frames.contains(&0)
            }
            Self::BackgroundTracking { group } => *group < 128,
            Self::Emitter { model } => model.valid(),
            Self::Camera { model } => model.valid(),
            Self::LayerSequence { word, group, blend } => *word != 0 && *group < 32 && *blend < 5,
            Self::Subtitle {
                starts,
                stops,
                baseline,
                ..
            } => {
                !starts.is_empty()
                    && !stops.is_empty()
                    && !starts.iter().any(|v| stops.contains(v))
                    && *baseline <= 1000
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Presentation {
    Overlay {
        frames: Vec<Frame>,
    },
    AllOut,
    Flash,
    Panorama,
    Clip {
        words: Vec<u16>,
        #[serde(default)]
        blend: u8,
        #[serde(default)]
        repeat: bool,
        #[serde(default)]
        selector: Option<usize>,
        #[serde(default)]
        stop: Vec<i16>,
        #[serde(default)]
        position: Option<[usize; 2]>,
        #[serde(default)]
        instance: Option<usize>,
        #[serde(default)]
        delay: Option<usize>,
        #[serde(default)]
        duration: Option<usize>,
        #[serde(default)]
        opacity: Option<usize>,
    },
    Credits {
        word: u16,
        background: [u8; 3],
        #[serde(default)]
        backdrops: Vec<u16>,
        pixels_per_second: u16,
    },
    Caption,
    CaptionAtlas {
        word: u16,
        rows: u16,
        #[serde(default)]
        stages: bool,
    },
    Notice {
        strip: u16,
        duration_ms: u32,
    },
}

impl Presentation {
    pub(crate) fn validate(&self) -> Result<(), LucaError> {
        match self {
            Self::Overlay { frames }
                if frames.is_empty()
                    || frames.len() > 256
                    || frames.iter().enumerate().any(|(i, f)| {
                        f.args.len() > 32
                            || f.planes.len() > 16
                            || frames[..i].iter().any(|v| v.args == f.args)
                            || !f.planes.iter().all(Plane::valid)
                    }) => {}
            Self::Clip {
                words,
                blend,
                selector,
                position,
                instance,
                delay,
                duration,
                opacity,
                ..
            } if *blend > 4
                || words.is_empty()
                || words.len() > 256
                || [selector, instance, delay, duration, opacity]
                    .iter()
                    .any(|idx| idx.is_some_and(|v| v >= 32))
                || position.is_some_and(|p| p.iter().any(|v| *v >= 32)) => {}
            Self::Credits {
                pixels_per_second: 0,
                ..
            }
            | Self::CaptionAtlas { rows: 0, .. }
            | Self::Notice { duration_ms: 0, .. } => {}
            _ => return Ok(()),
        }
        Err(LucaError::Invalid(
            "invalid task presentation profile".into(),
        ))
    }
}
