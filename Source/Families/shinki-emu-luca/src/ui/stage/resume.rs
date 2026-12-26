//! Save only live presentation requests, never decoded images, audio streams
//! or host timestamps that would be mistaken for the new session's clock.
use super::*;
use crate::{
    profile_model::BehaviorProfile,
    task::{TASK_TABLE_ENTRY, TaskTable},
    vm::state::State,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Cue {
    request: TaskRequest,
    start: u64,
}
impl Cue {
    pub(super) fn start_at(&self) -> u64 {
        self.start
    }
    pub(super) fn new(request: &TaskRequest, start: u64) -> Self {
        Self {
            request: request.clone(),
            start,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageSnapshot {
    now: u64,
    cues: Vec<Cue>,
    pub(crate) textures: BTreeMap<u16, u64>,
    pub(crate) subtitle: Option<(i32, u16, Option<String>)>,
}

impl Stage {
    pub(super) fn local_time(&self, host: u64) -> u64 {
        self.epoch.map_or(host, |(at, from)| {
            from.saturating_add(host.saturating_sub(at))
        })
    }
    pub(crate) fn snapshot(
        &self,
        host: u64,
        textures: BTreeMap<u16, u64>,
        subtitle: Option<(i32, u16, Option<String>)>,
    ) -> Option<StageSnapshot> {
        let cues: Vec<_> = self
            .pans
            .values()
            .map(|p| &p.cue)
            .chain(self.overlays.values().map(|p| &p.cue))
            .chain(self.particles.values().map(|p| &p.cue))
            .chain(self.captions.values().map(|p| &p.cue))
            .chain(self.flash.as_ref().map(|f| &f.cue))
            .cloned()
            .collect();
        if cues.is_empty() && textures.is_empty() && subtitle.is_none() {
            return None;
        }
        Some(StageSnapshot {
            now: self.local_time(host),
            cues,
            textures,
            subtitle,
        })
    }

    pub(crate) fn restore(
        stamp: &StageSnapshot,
        index: &ResourceIndex,
        profile: Option<&BehaviorProfile>,
        state: &State,
        language: &str,
        expand: impl Fn(&str) -> String,
    ) -> Result<Self, LucaError> {
        let mut staged = Self::default();
        if stamp.cues.len() > 256
            || stamp.textures.len() > 2048
            || stamp
                .textures
                .keys()
                .any(|&id| index.animated_header(id).is_none())
            || stamp.subtitle.as_ref().is_some_and(|(_, base, text)| {
                *base > 1000 || text.as_ref().is_some_and(|t| t.len() > 256 * 1024)
            })
        {
            return Err(invalid());
        }
        if !stamp.cues.is_empty() {
            let table = TaskTable::parse(&index.entry_bytes(TASK_TABLE_ENTRY)?)?;
            let profile = profile.ok_or_else(invalid)?;
            for cue in &stamp.cues {
                let request = &cue.request;
                if !request.has_id
                    || request.arguments.len() > u16::MAX as usize
                    || cue.start > stamp.now
                {
                    return Err(invalid());
                }
                let name = table.name(request.id).ok_or_else(invalid)?;
                let program = profile.presentations.get(name).ok_or_else(invalid)?;
                if matches!(program, Presentation::Credits { .. } | Presentation::AllOut) {
                    return Err(invalid());
                }
                let ctx = Context {
                    tracks: profile.task_tracks.get(name),
                    index,
                    language,
                    now: cue.start,
                    names: &state.tables.titles,
                };
                if !staged.start(program, request, ctx, &expand)? {
                    return Err(invalid());
                }
            }
        }
        // Keep an uncommitted stage paused even while the title fades out.
        staged.epoch = Some((u64::MAX, stamp.now));
        Ok(staged)
    }
    pub(crate) fn rebase(&mut self, now: u64) {
        if let Some((host, _)) = &mut self.epoch {
            *host = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restore_can_start_in_a_younger_host_clock() {
        let mut stage = Stage {
            epoch: Some((u64::MAX, 9_000_000)),
            ..Default::default()
        };
        assert_eq!(stage.local_time(600), 9_000_000);
        stage.rebase(10_000);
        assert_eq!(stage.local_time(40_000), 9_030_000);
        assert!(stage.snapshot(40_000, Default::default(), None).is_none());
        let snap = stage
            .snapshot(
                40_000,
                BTreeMap::from([(55, 1000)]),
                Some((1, 850, Some("caption".into()))),
            )
            .unwrap();
        let raw = serde_json::to_vec(&snap).unwrap();
        assert_eq!(serde_json::from_slice::<StageSnapshot>(&raw).unwrap(), snap);
    }
}
