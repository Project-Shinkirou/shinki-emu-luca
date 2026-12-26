use super::*;

fn fixture() -> (Model, Arc<Data>, State) {
    let json: serde_json::Value =
        serde_json::from_str(include_str!("../../../../../../../Assets/Profiles.json")).unwrap();
    let m: Model = serde_json::from_value(
        json.as_array()
            .unwrap()
            .iter()
            .find_map(|v| v.get("island")?.get("collection"))
            .unwrap()
            .clone(),
    )
    .unwrap();
    let data = Data {
        roster: vec![String::new(); 38],
        partners: [2, 3, 4, 5, 6, 7, 8, 10, 11, 12, 13],
        name_words: [1; 15],
        map: [[0; 2]; 24],
        free: [[0; 2]; 22],
        partner: [[0; 2]; 19],
    };
    let mut s = State::new();
    let t = Arc::make_mut(&mut s.tables);
    let mut add = |name: String| {
        t.symbols.insert(name, t.symbols.len() as u16 + 1);
    };
    for k in [
        EVENT, TUTORIAL, OPPONENT, ENEMY, MAP_RESULT, SORT, DECK_INDEX,
    ] {
        add(k.into());
    }
    for i in 1..=3 {
        for j in 1..=3 {
            add(deck_name(i, j))
        }
    }
    for arr in [
        MAP_LIST,
        RANKS,
        CAPTURE_LIST,
        ACQUISITIONS,
        OWNED,
        VIEWED,
        BAITS,
        SEEN_BAITS,
    ] {
        for i in 0..m.card_count {
            add(format!("{arr}[{i}]"))
        }
    }
    (m, Arc::new(data), s)
}

#[test]
fn empty_map_has_a_return_and_no_adversary() {
    let (m, data, mut s) = fixture();
    let mut raw = [0; 18];
    raw[0] = 1;
    raw[2..4].copy_from_slice(&symbol(&s, MAP_RESULT).unwrap().to_le_bytes());
    let req = TaskRequest::from_body(&raw);
    let mut page = Collection::new(&m, data.clone(), Mode::Map, &req, &s).unwrap();
    assert!(page.enemies.is_empty());
    page.handle(Command::Cancel);
    assert_eq!(page.finish(&mut s), Some(Some(99)));
    assert_eq!(read(&s, OPPONENT), Some(0));
    s.set_int(symbol(&s, TUTORIAL).unwrap(), 1);
    let mut page = Collection::new(&m, data, Mode::Map, &req, &s).unwrap();
    page.handle(Command::Confirm);
    assert_eq!(page.finish(&mut s), Some(Some(98)));
    for name in [OPPONENT, ENEMY] {
        assert_eq!(read(&s, name), Some(6));
    }
}

#[test]
fn repeated_cards_move_and_cancel_discards_the_draft() {
    let (m, data, mut s) = fixture();
    for (i, id) in [5, 2, 5].into_iter().enumerate() {
        s.set_int(element(&s, CAPTURE_LIST, i as i32).unwrap(), id)
    }
    s.set_int(element(&s, ACQUISITIONS, 0).unwrap(), 9);
    s.set_int(element(&s, ACQUISITIONS, 1).unwrap(), 5);
    let mut p = Collection::new(
        &m,
        data,
        Mode::Deck,
        &TaskRequest::from_body(&[1, 0, 0, 0]),
        &s,
    )
    .unwrap();
    assert_eq!(p.owned, vec![5, 2]);
    for b in [
        Button::Edit,
        Button::Card(2),
        Button::Card(5),
        Button::Card(2),
        Button::Card(9),
    ] {
        p.focus = b;
        p.activate();
    }
    assert_eq!(p.editor.draft, [0, 5, 2]);
    p.handle(Command::Cancel);
    assert_eq!(p.editor.draft, [0; 3]);
    p.handle(Command::Cancel);
    assert!(p.dismiss());
    assert_eq!(p.finish(&mut s), Some(None));
    assert_eq!(read(&s, &deck_name(1, 1)), Some(0));
    assert_eq!(cards(&s, m.card_count), Some(vec![5, 2]));
}

#[test]
fn tutorial_resumes_at_the_editor_and_only_saves_on_confirmation() {
    let (m, data, mut s) = fixture();
    let req = TaskRequest::from_body(&[3, 0, 2, 0]);
    s.set_int(element(&s, CAPTURE_LIST, 0).unwrap(), 5);
    let open = |state: &State| Collection::new(&m, data.clone(), Mode::Deck, &req, state).unwrap();
    let mut page = open(&s);
    for (buttons, code) in [
        (vec![], 32),
        (vec![Button::Start], 33),
        (vec![Button::Edit], 36),
        (vec![Button::Slot(1)], 37),
        (vec![Button::Card(5), Button::Save], 38),
    ] {
        for b in buttons {
            page.focus = b;
            page.activate();
        }
        assert_eq!(page.finish(&mut s), Some(None));
        assert_eq!(read(&s, EVENT), Some(code));
        let last = page;
        page = open(&s);
        page.resume(&last);
        assert_eq!(page.exit, None);
        assert_eq!(
            read(&s, &deck_name(1, 2)),
            Some(if code == 38 { 5 } else { 0 })
        );
    }
    page.handle(Command::Confirm);
    assert_eq!(page.finish(&mut s), Some(None));
    assert_eq!(read(&s, EVENT), Some(0));
    assert_eq!(array(&s, RANKS).sum::<i32>(), 0);
}
