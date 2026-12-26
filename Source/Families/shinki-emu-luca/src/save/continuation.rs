//! Portable continuation for the core's own snapshots. Native slot checks
//! remain edition-specific. Never transfer a byte offset based on an entry
//! number, a file name, or a decodable instruction boundary alone.
use super::native::{self, NativeScriptPosition};
use crate::profile::ResourceIndex;
use crate::profile_model::BehaviorProfile;
use crate::script::{self, opcode::Sem};
use crate::vm::{
    exec::{Vm, VmScriptFrame, decode_signed_label},
    state::fixed_body,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Location {
    slot: u32,
    offset: u32,
    name: String,
    aux: u16,
    shape: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Continuation {
    edition: String,
    declarations: [u8; 32],
    prompt: Location,
    choice: bool,
    callers: Vec<Location>,
}

fn field(h: &mut Sha256, data: &[u8]) {
    h.update((data.len() as u64).to_le_bytes());
    h.update(data);
}

fn declarations(index: &ResourceIndex) -> Option<[u8; 32]> {
    let mut h = Sha256::new();
    for key in [
        "_task",
        "_varname",
        "_varstrname",
        "_varnum",
        "_varstr",
        "_shakelist",
        "_scissor_trianglelist",
    ] {
        field(&mut h, &index.entry_bytes(key).ok()?);
    }
    Some(h.finalize().into())
}

/// Compare whole scripts including offsets, operand widths, tags, local
/// branches and text. Only replace a named inter-script destination word
/// with the exact owner and its nonempty set of labels. No fuzzy matching.
fn shape(vm: &Vm, index: &ResourceIndex, slot: u32, name: &str, offset: u32) -> Option<[u8; 32]> {
    if slot == 0 || index.script_slot(name)? != slot {
        return None;
    }
    let script = script::decode(&index.script(name).ok()?).ok()?;
    script.instruction_at(offset as usize)?;
    let mut h = Sha256::new();
    field(&mut h, name.as_bytes());
    h.update(slot.to_le_bytes());
    for row in script.instructions() {
        h.update(u32::try_from(row.pos).ok()?.to_le_bytes());
        h.update(row.len.to_le_bytes());
        h.update([row.opcode, row.flag]);
        let sem = vm.semantic(row.opcode)?;
        if matches!(sem, Sem::Farcall | Sem::Jump) {
            let body = fixed_body(row).ok()?;
            let skip = if sem == Sem::Farcall { 2 } else { 0 };
            let (owner, rest) = decode_signed_label(body.get(skip..)?).ok()?;
            if !owner.is_empty() && rest.len() == 4 {
                let dest_slot = index.script_slot(&owner)?;
                let addr = u32::from_le_bytes(rest.try_into().ok()?);
                let labels = vm.state().tables.labels.get(&dest_slot)?;
                let keys: Vec<_> = labels.iter().filter(|(_, pos)| **pos == addr).collect();
                if keys.is_empty() {
                    return None;
                }
                h.update([1]);
                field(&mut h, row.params.get(..row.params.len().checked_sub(4)?)?);
                h.update(dest_slot.to_le_bytes());
                h.update((keys.len() as u32).to_le_bytes());
                for (label, _) in keys {
                    field(&mut h, label.as_bytes());
                }
                continue;
            }
        }
        h.update([0]);
        field(&mut h, &row.params);
    }
    Some(h.finalize().into())
}

impl Continuation {
    pub(crate) fn capture(
        vm: &Vm,
        index: &ResourceIndex,
        profile: &BehaviorProfile,
    ) -> Option<Self> {
        profile.compatibility_root.as_ref()?;
        let choice = vm.at_prompt(true);
        if !choice && !vm.at_prompt(false) {
            return None;
        }
        let epoch = profile.exe_sha256.clone()?;
        let loc = |slot, offset, name: String, aux| {
            let shape = shape(vm, index, slot, &name, offset)?;
            Some(Location {
                slot,
                offset,
                name,
                aux,
                shape,
            })
        };
        let pos = vm.script_position()?;
        let prompt = loc(pos.script_slot, pos.script_offset, vm.script_name()?, 0)?;
        let frames = vm.return_stack();
        if frames.len() > native::NATIVE_BODY_FRAME_SLOTS {
            return None;
        }
        let callers = frames
            .into_iter()
            .map(|f| loc(f.slot, f.return_offset, f.name, f.aux))
            .collect::<Option<_>>()?;
        Some(Self {
            edition: epoch,
            choice,
            declarations: declarations(index)?,
            prompt,
            callers,
        })
    }

    pub(crate) fn sibling(&self, profile: &BehaviorProfile) -> bool {
        profile.related_to(&self.edition)
    }

    pub(crate) fn resolve(
        &self,
        vm: &Vm,
        index: &ResourceIndex,
        profile: &BehaviorProfile,
        name: &str,
        position: NativeScriptPosition,
    ) -> Option<Vec<VmScriptFrame>> {
        if !self.sibling(profile)
            || self.callers.len() > native::NATIVE_BODY_FRAME_SLOTS
            || self.prompt.name != name
            || self.prompt.slot != position.script_slot
            || self.prompt.offset != position.script_offset
            || declarations(index)? != self.declarations
        {
            return None;
        }
        for loc in std::iter::once(&self.prompt).chain(&self.callers) {
            if shape(vm, index, loc.slot, &loc.name, loc.offset)? != loc.shape {
                return None;
            }
        }
        self.callers
            .iter()
            .map(|c| {
                Some(VmScriptFrame {
                    slot: c.slot,
                    return_offset: c.offset,
                    name: c.name.clone(),
                    aux: c.aux,
                    build_time: native::script_build_time(index, c.slot)?,
                    handle: index.script_handle(c.slot)?,
                })
            })
            .collect()
    }

    pub(crate) fn is_prompt(&self, vm: &Vm) -> bool {
        vm.at_prompt(self.choice)
    }
}
