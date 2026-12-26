//! Native queries for the package family with the island and tournament
//! extensions. Resolve all script variables by their declared names.
//! A missing symbol or unsupported form stays unresolved.
use super::{array, element, item, read, write};
use crate::vm::state::State;
pub(super) mod bindings;
mod collection;
mod feed;
pub(super) mod panels;
mod tennis;

const UNLOCKED: &str = "G_RB_TABLE_TENNIS_FREE_MATCH_RELEASE_CHARACTER_FLAG_START_INDEX";
const WON: &str = "progress_winner_character_list";
const CAPTURE_LIST: &str = "SHIMAMON_LIST";
const ACQUISITIONS: &str = "SHIMAMON_GET_LIST";
const RANKS: &str = "ranking_character_id";

/// Explicit placeholders for native rules whose numeric parameters have
/// not been established. Never infer victory, a score, or a capture.
pub(super) fn placeholder(name: &str) -> Option<&'static str> {
    Some(match name {
        "TableTennis" => "placeholder: return window and scoring table",
        "RB_mng_table_tennis_flow" => "placeholder: return window, equipment and damage rules",
        "ShimakingFight" => "placeholder: card stats, skill and damage rules",
        "ShimakingCapture" => "placeholder: capture probability by location and bait",
        "GetRecord" => "placeholder: conditional record parameter",
        "Mayohiga" => "placeholder: unbound interlude mode",
        _ => return None,
    })
}

/// The label catalogs are stored in zero-terminated debug-menu strings.
/// Parse these as data, independently of any callable body or branch.
pub(super) fn read_labels(
    tables: &mut crate::vm::tables::ScriptTables,
    resources: &crate::profile::ResourceIndex,
    profile: &crate::script::profile::ScriptProfile,
) -> Result<(), crate::error::LucaError> {
    use crate::{
        script,
        task::TaskTable,
        vm::{exec::decode_signed_label, state::fixed_body},
    };
    let Some(name) = resources.script_name_for_slot(1, 0) else {
        return Ok(());
    };
    let tasks = TaskTable::parse(&resources.entry_bytes("_task")?)?;
    // The compiler stores both a dispatch label and the individual scenario
    // labels. Bind the character-specific labels to the actual callee; other
    // scripts have their own zNN labels in unrelated number spaces.
    if let Some((&owner, entries)) = tables.labels.iter().find(|(_, labels)| {
        labels.contains_key("call_scenario_label") && labels.contains_key("table_tennis_flow")
    }) {
        let start = entries["call_scenario_label"];
        let end = entries.get("play_tournament").copied().unwrap_or(u32::MAX);
        if let Some(dispatcher) = resources.script_name_for_slot(owner, start) {
            let code = script::decode(&resources.script(&dispatcher)?)?;
            for op in code.instructions() {
                if op.pos < start as usize
                    || op.pos >= end as usize
                    || profile.semantic(op.opcode) != Some(script::opcode::Sem::Farcall)
                {
                    continue;
                }
                let field = fixed_body(op)?
                    .get(2..)
                    .ok_or(crate::error::LucaError::NotFound)?;
                let (callee, tail) = decode_signed_label(field)?;
                let Some(target) = tail.first_chunk::<4>().copied().map(u32::from_le_bytes) else {
                    continue;
                };
                if let Some(labels) = resources
                    .script_slot(&callee)
                    .and_then(|k| tables.labels.get(&k))
                {
                    for (label, &offset) in labels {
                        if offset == target
                            && let Some(id) =
                                label.strip_prefix('z').and_then(|n| n.parse::<i32>().ok())
                        {
                            tables.scenarios.insert(id);
                        }
                    }
                }
            }
        }
    }
    let decoded = script::decode(&resources.script(&name)?)?;
    for (at, row) in decoded.instructions().iter().enumerate() {
        if profile.semantic(row.opcode) != Some(script::opcode::Sem::Task) {
            continue;
        }
        let body = fixed_body(row)?;
        if body.len() < 14
            || tasks.name(u16::from_le_bytes([body[0], body[1]])) != Some("DebugSelect")
        {
            continue;
        }
        let (label, _) = decode_signed_label(&body[12..])?;
        let menu: Vec<_> = label.split("$d").collect();
        if menu.len() == 58 && menu.iter().skip(2).all(|line| line.contains("称号_")) {
            for (i, line) in menu.iter().enumerate().skip(2) {
                if let Some((_, text)) = line.split_once("称号_") {
                    tables.titles.insert(i as i16, text.to_owned());
                }
            }
        } else if menu.len() == 104 {
            // The menu lists rare entries first. Confirm a complete run of
            // distinct immediate assignments instead of treating row order
            // as the collection id or reversing other arrays.
            let mut labels = std::collections::BTreeMap::new();
            let mut variable = None;
            for row in &decoded.instructions()[at + 1..] {
                match profile.semantic(row.opcode) {
                    Some(script::opcode::Sem::Equn) => {
                        let [a, b, c, d] = fixed_body(row)? else {
                            break;
                        };
                        let var = u16::from_le_bytes([*a, *b]);
                        if *variable.get_or_insert(var) != var {
                            break;
                        }
                        let id = i16::from_le_bytes([*c, *d]);
                        if id <= 0 || id as usize >= menu.len() || labels.contains_key(&id) {
                            break;
                        }
                        labels.insert(id, menu[labels.len() + 1].to_owned());
                        if labels.len() + 1 == menu.len() {
                            tables.collection = labels;
                            break;
                        }
                    }
                    Some(
                        script::opcode::Sem::Ifn
                        | script::opcode::Sem::Ify
                        | script::opcode::Sem::Goto,
                    ) => {}
                    _ => break,
                }
            }
        }
    }
    Ok(())
}

fn count(state: &State, bank: &str) -> Option<i32> {
    element(state, bank, 0)?;
    i32::try_from(array(state, bank).filter(|&value| value != 0).count()).ok()
}

fn rank(state: &State, id: i32) -> Option<i32> {
    element(state, RANKS, 0)?;
    Some(
        array(state, RANKS)
            .position(|v| v == id && id > 0)
            .map_or(0, |i| i as i32 + 1),
    )
}

fn player(team: i32, seat: i32) -> Option<i32> {
    if (0..2).contains(&team) && (0..2).contains(&seat) {
        Some(team * 2 + seat)
    } else {
        None
    }
}

fn deck_name(number: i32, slot: i32) -> String {
    format!("player_deck_list_{number}_{slot}")
}

/// Portrait numbers and scenario groups diverge at the actor with three
/// age variants. The dispatcher has no group 14 and omits some phases.
fn scenario(state: &State, actor: i32, phase: i32) -> Option<i32> {
    if state.tables.scenarios.is_empty() || !(0..=9).contains(&phase) {
        return None;
    }
    let group = match actor {
        2..=5 => actor,
        6 => match read(state, "うみ幼児化レベル")? {
            age @ 0..=2 => 6 + age,
            _ => return None,
        },
        7..=11 => actor + 2,
        12 | 13 => actor + 3,
        _ => return None,
    };
    let label = group * 10 + phase;
    Some(if state.tables.scenarios.contains(&label) {
        label
    } else {
        0
    })
}

fn eligible_partner(actor: i32) -> bool {
    (2..=13).contains(&actor) && actor != 9
}

fn winners(state: &State, bank: &str) -> Option<Vec<i32>> {
    let mut list = Vec::new();
    for id in 2..=13 {
        if (bank != WON || eligible_partner(id)) && item(state, bank, id)? != 0 {
            list.push(id);
        }
    }
    Some(list)
}

pub(super) fn query(state: &State, name: &str, args: &[i32]) -> Option<i32> {
    match (name, args) {
        ("get_enemy_id", []) => read(state, "enemy_id"),
        ("get_feed_setting_max", []) => read(state, "feed_setting_max"),
        ("get_table_tennis_score", []) => read(state, "get_table_tennis_score"),
        ("table_tennis_play_mode", []) => read(state, "table_tennis_play_mode"),
        ("天善と卓球をした回数", []) => count_games(state),
        ("島モンの所持数", []) => count(state, CAPTURE_LIST),
        ("has_shimamon", [id]) if *id > 0 => {
            element(state, CAPTURE_LIST, 0)?;
            Some(i32::from(array(state, CAPTURE_LIST).any(|v| v == *id)))
        }
        ("エサを所持している", [id]) => {
            item(state, "L_SFIGHT_FEED_FLAG_INDEX", id.checked_sub(1)?)
        }
        ("エサを過去に手に入れたことがある", [id]) => {
            item(state, "G_SFIGHT_FEED_FLAG_INDEX", id.checked_sub(1)?)
        }
        ("check_capture_spot_feed_settings", []) => {
            count(state, "SFIGHT_CAPTURE_SPOT_FEED_FLAG_INDEX").map(|n| i32::from(n > 0))
        }
        ("対戦回数", [id]) => item(
            state,
            "battle_character_record_game_count",
            id.checked_sub(1)?,
        ),
        ("勝利回数", [id]) => item(
            state,
            "battle_character_record_win_count",
            id.checked_sub(1)?,
        ),
        ("ランキングに参戦している", [id]) => {
            rank(state, *id).map(|n| i32::from(n > 0))
        }
        ("自分のランキング", []) => {
            let pos = rank(state, 1)?;
            // An empty slot cannot satisfy a top-N test. Do not promote a
            // character with no recorded rank to the head of the table.
            if pos == 0 {
                i32::try_from(array(state, RANKS).count() + 1).ok()
            } else {
                Some(pos)
            }
        }
        ("プレイヤーのデッキにセットしている", [id]) if *id > 0 => {
            let mut found = false;
            for deck in 1..=3 {
                for slot in 1..=3 {
                    found |= read(state, &deck_name(deck, slot))? == *id;
                }
            }
            Some(i32::from(found))
        }
        ("称号を獲得したことがある", [id]) if *id > 0 => {
            element(state, "title_list", 0)?;
            Some(i32::from(array(state, "title_list").any(|v| v == *id)))
        }
        ("get_RB_table_tennis_game_match", []) => read(state, "game_match"),
        ("get_RB_table_tennis_game_mode", []) => read(state, "game_mode"),
        ("get_RB_table_tennis_game_place", []) => read(state, "game_place"),
        // This request immediately follows the opponent selector. Only
        // return its paired preview for the same seat and selection.
        ("get_RB_table_tennis_character_place", [actor])
            if (2..=13).contains(actor)
                && read(state, "島ポン選択決定") == Some(*actor)
                && item(state, "player_id", 2) == Some(*actor) =>
        {
            read(state, "game_place")
        }
        ("get_RB_table_tennis_character_scenario_label", [id, phase]) => {
            scenario(state, *id, *phase)
        }
        ("get_RB_table_tennis_tournament_state", []) => read(state, "tournament_state"),
        ("get_RB_table_tennis_winner_team_type", []) => read(state, "winner_team_type"),
        ("get_RB_table_tennis_player_id", [team, seat]) => {
            item(state, "player_id", player(*team, *seat)?)
        }
        ("RB_卓球_パートナー", []) => item(state, "player_id", player(0, 1)?),
        (
            "RB_卓球_キャラクターとの対戦回数" | "get_RB_table_tennis_character_battle_count",
            [id],
        ) => item(state, "character_battle_count", *id),
        ("RB_卓球_羽依里の装備が天善固有装備かどうか", []) => {
            read(state, "RB卓球フラグ_羽依里の装備を天善固有装備に変更")
        }
        ("get_RB_table_tennis_free_match_release_character_num", []) => {
            i32::try_from(winners(state, UNLOCKED)?.len()).ok()
        }
        ("get_RB_table_tennis_team_set_character_id1", [id]) => {
            item(state, "team_set_character1", *id)
        }
        ("get_RB_table_tennis_team_set_character_id2", [id]) => {
            item(state, "team_set_character2", *id)
        }
        ("is_RB_table_tennis_progress_winner_character", []) => {
            Some(i32::from(!winners(state, WON)?.is_empty()))
        }
        _ => None,
    }
}

fn count_games(state: &State) -> Option<i32> {
    element(state, "play_mode_game_count", 0)?;
    Some(array(state, "play_mode_game_count").fold(0, i32::saturating_add))
}

fn append_unique(state: &mut State, bank: &str, value: i32) -> Option<()> {
    let mut first_empty = None;
    for i in 0.. {
        let Some(k) = element(state, bank, i) else {
            break;
        };
        match state.int(k) {
            n if n == value => return Some(()),
            0 if first_empty.is_none() => first_empty = Some(k),
            _ => {}
        }
    }
    state.set_int(first_empty?, value);
    Some(())
}

pub(super) fn assign(state: &mut State, name: &str, args: &[i32]) -> Option<i32> {
    match (name, args) {
        ("set_syougou" | "rescine_syougou", []) => {
            let id = read(state, "選択")?;
            if id <= 0 {
                return None;
            }
            let current = super::symbol(state, "title")?;
            let local = element(state, "title_local_flag", id - 1)?;
            if name == "set_syougou" {
                append_unique(state, "title_list", id)?;
                state.set_int(local, 1);
                state.set_int(current, id);
            } else {
                // Revoking the equipped title must not erase an earlier
                // acquisition from the historical title list.
                state.set_int(local, 0);
                if state.int(current) == id {
                    state.set_int(current, 0);
                }
            }
            Some(id)
        }
        ("debug_setrank", [position]) => place_in_ranking(state, 1, *position),
        ("debug_setchrrank", [id, position]) => place_in_ranking(state, *id, *position),
        ("set_RB_table_tennis_game_place", [place]) => write(state, "game_place", *place),
        ("set_RB_table_tennis_tournament_enemy_team_id", [id]) => {
            write(state, "tournament_enemy_team_id", *id)
        }
        ("restart_RB_table_tennis_playlog_index", []) => write(state, "playlog_index", 0),
        ("restart_RB_table_tennis_tournament_state", []) => write(state, "tournament_state", 0),
        (
            "set_RB_table_tennis_player_id" | "set_RB_table_tennis_player_entry_type",
            [team, seat, v],
        ) => {
            let bank = if name.ends_with("_id") {
                "player_id"
            } else {
                "player_entry"
            };
            let index = element(state, bank, player(*team, *seat)?)?;
            state.set_int(index, *v);
            Some(*v)
        }
        ("on_RB_table_tennis_story_flag", [bit]) => {
            let flags = read(state, "progress_story_flag")?;
            write(state, "progress_story_flag", flags | bit)
        }
        ("キャラクターのデッキを変更する", [id, position, card])
            if *id > 0 && *position > 0 && *card > 0 =>
        {
            let name = format!("character_deck_list_{id:02}_{position}");
            write(state, &name, *card)?;
            Some(1)
        }
        ("add_shimamon", [id]) if *id > 0 => {
            let flag = element(state, "SFIGHT_LIBRARY_FLAG_STATE_GET", id - 1)?;
            // Check both lists before committing any part of the update.
            if ![CAPTURE_LIST, ACQUISITIONS]
                .iter()
                .all(|bank| array(state, bank).any(|v| v == 0 || v == *id))
            {
                return None;
            }
            append_unique(state, CAPTURE_LIST, *id)?;
            append_unique(state, ACQUISITIONS, *id)?;
            state.set_int(flag, 1);
            Some(1)
        }
        _ => query(state, name, args),
    }
}

fn place_in_ranking(state: &mut State, id: i32, position: i32) -> Option<i32> {
    // The table has 1-based character ids and script variables start at [0].
    if id <= 0 || position <= 0 {
        return None;
    }
    element(state, RANKS, id - 1)?;
    let target = element(state, RANKS, position - 1)?;
    let old = array(state, RANKS).position(|value| value == id);
    if let Some(old) = old {
        let previous = element(state, RANKS, old as i32)?;
        let displaced = state.int(target);
        state.set_int(previous, displaced);
    }
    state.set_int(target, id);
    Some(position)
}

pub(super) fn notify(state: &mut State, task: &str, body: &[u8]) -> bool {
    match (task, body) {
        ("GetRecord", [lo, hi]) => {
            let id = i32::from(i16::from_le_bytes([*lo, *hi]));
            if id < 0 {
                return false;
            }
            let mut left = id;
            for bank in ["rc_flag", "rc_flag2", "rc_flag3"] {
                if let Some(index) = element(state, bank, left) {
                    state.set_int(index, 1);
                    return true;
                }
                left -= array(state, bank).count() as i32;
                if left < 0 {
                    break;
                }
            }
            false
        }
        _ => false,
    }
}
