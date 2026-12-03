//! Changing a running table's settings with people at it
//! ([`TableHost::change_settings`], [`Event::Change`]): the hand in play
//! keeps its own, the next one gets the new ones, and no one's chips move.

use ducy_host::runner::{
    Action, Event, PlayerCommand, RotationGame, RunnerConfig, RunnerUpdate, Step, TableChange,
    TableResult, TableRunner,
};
use ducy_host::{Command, HostSnapshot, TableHost, TableSettings};
use ducy_play::{Table, TableRules, TableSeat};

/// A club table: four empty seats, blinds 1/2, buy-ins 40 to 200, auto deal.
fn runner() -> TableRunner {
    let seats = (0..4).map(|_| TableSeat::empty()).collect();
    let table = Table::new(TableRules::no_limit_holdem(1, 2), seats, 40, 3).unwrap();
    let host = TableHost::without_host(table, 20_000, 40, 200).unwrap();
    TableRunner::new(
        host,
        RunnerConfig {
            id: "t1".into(),
            next_hand_ms: 100,
            ..RunnerConfig::default()
        },
    )
}

fn cmd(id: &str, c: Command) -> Event {
    Event::Cmd {
        id: id.into(),
        cmd: PlayerCommand::Table(c),
        online: Some(true),
    }
}

/// `id` joins and is given 100 chips.
fn sit(r: &mut TableRunner, id: &str, seat: usize, now: u64) -> Step {
    r.event(
        cmd(
            id,
            Command::Join {
                name: id.to_uppercase(),
            },
        ),
        now,
    );
    r.event(cmd(id, Command::RequestChips { amount: 100 }), now);
    r.event(Event::Chips { seat, ok: true }, now)
}

fn results(step: &Step) -> Vec<&TableResult> {
    step.actions
        .iter()
        .filter_map(|a| match a {
            Action::Engine(r) => Some(r.as_ref()),
            _ => None,
        })
        .collect()
}

fn refused(step: &Step) -> bool {
    step.actions
        .iter()
        .any(|a| matches!(a, Action::Refused { .. }))
}

/// Wakes the runner whenever it asks until a hand is dealt; the time then.
fn deal(r: &mut TableRunner, mut wake: Option<u64>) -> u64 {
    while let Some(t) = wake {
        assert!(t < 600_000, "no hand dealt");
        let step = r.event(Event::Wake, t);
        if r.host().table().in_hand() {
            return t;
        }
        wake = step.wake;
    }
    panic!("no hand dealt");
}

/// Everyone checks or calls until the hand is over.
fn play_out(r: &mut TableRunner, players: &[&str], now: u64) -> Step {
    let mut last = r.event(Event::State, now);
    while r.host().table().in_hand() {
        let seat = r.host().table().to_act().expect("someone to act");
        let legal = r.host().table().view(seat).legal.expect("their turn");
        let kind = if legal.can_check { "check" } else { "call" };
        let seq = r.host().seq();
        last = r.event(
            cmd(
                players[seat],
                Command::Act {
                    seq,
                    kind: kind.into(),
                    amount: 0,
                },
            ),
            now,
        );
    }
    last
}

/// Every chip at the table between hands: stacks and chips waiting.
fn chips(r: &TableRunner) -> u64 {
    assert!(!r.host().table().in_hand());
    r.host().seated().iter().map(|p| p.chips).sum()
}

/// Blinds 5/10 with an ante of 1, buy-ins 300 to 1000, 30 s to act.
fn bigger(r: &TableRunner) -> TableSettings {
    TableSettings {
        rules: TableRules::no_limit_holdem(5, 10).with_ante(1),
        buy_in: Some((300, 1000)),
        turn_ms: 30_000,
        ..r.host().settings()
    }
}

fn change(settings: TableSettings) -> Event {
    Event::Change(Box::new(TableChange {
        game: "nlhe".into(),
        rotation: Vec::new(),
        settings,
    }))
}

#[test]
fn a_change_during_a_hand_waits_for_the_next_one() {
    let mut r = runner();
    sit(&mut r, "a", 0, 0);
    let step = sit(&mut r, "b", 1, 0);
    let t = deal(&mut r, step.wake);
    let before = r.host().settings();
    let new = bigger(&r);
    let step = r.event(change(new.clone()), t + 10);
    assert!(!refused(&step));
    // The hand in play keeps its blinds; the change waits.
    assert_eq!(r.host().settings(), before);
    assert_eq!(r.host().pending_settings(), Some(&new));
    let view = &results(&step).last().unwrap().state;
    assert_eq!((view.small_blind, view.big_blind), (1, 2));
    // A request now is for the next hand: held to its limits.
    let seq = r.host().seq();
    r.event(cmd("a", Command::RequestChips { amount: 10 }), t + 15);
    assert_eq!(r.host().seq(), seq, "under the new minimum");
    // Over: the table has the new settings, and stacks are as the hand left them.
    play_out(&mut r, &["a", "b"], t + 20);
    assert_eq!(r.host().settings(), new);
    assert_eq!(r.host().pending_settings(), None);
    assert_eq!(chips(&r), 200);
    // Stacks under the new minimum stay; a request is held to the new limits.
    let a = r
        .host()
        .seated()
        .iter()
        .find(|p| p.client_id == "a")
        .unwrap()
        .chips;
    assert!(a < 300);
    let seq = r.host().seq();
    r.event(cmd("a", Command::RequestChips { amount: 10 }), t + 30);
    assert_eq!(r.host().seq(), seq, "too few for the new minimum");
    r.event(cmd("a", Command::RequestChips { amount: 2000 }), t + 30);
    assert_eq!(r.host().seq(), seq, "too many for the new maximum");
    r.event(cmd("a", Command::RequestChips { amount: 800 }), t + 30);
    assert_eq!(r.host().chip_requests()[0].amount, 800);
    r.event(Event::Chips { seat: 0, ok: true }, t + 30);
    assert_eq!(chips(&r), 1000);
    // The next hand is dealt with them.
    let step = r.event(Event::State, t + 40);
    let t = deal(&mut r, step.wake);
    let view = r.host().host_view();
    assert_eq!((view.small_blind, view.big_blind), (5, 10));
    play_out(&mut r, &["a", "b"], t + 10);
    assert_eq!(chips(&r), 1000);
}

#[test]
fn a_change_between_hands_takes_effect_at_once() {
    let mut r = runner();
    sit(&mut r, "a", 0, 0);
    sit(&mut r, "b", 1, 0);
    assert!(!r.host().table().in_hand());
    let new = bigger(&r);
    let step = r.event(change(new.clone()), 10);
    assert!(!refused(&step));
    assert_eq!(r.host().settings(), new);
    assert_eq!(r.host().pending_settings(), None);
    let view = &results(&step).last().unwrap().state;
    assert_eq!((view.small_blind, view.big_blind), (5, 10));
    // No one's stack changed, though both are under the new minimum.
    let stacks: Vec<u64> = r.host().seated().iter().map(|p| p.chips).collect();
    assert_eq!(stacks, [100, 100]);
    let t = deal(&mut r, step.wake);
    let view = r.host().host_view();
    assert_eq!((view.small_blind, view.big_blind, view.ante), (5, 10, 1));
    play_out(&mut r, &["a", "b"], t + 10);
    assert_eq!(chips(&r), 200);
}

#[test]
fn settings_the_table_cant_take_are_refused() {
    let mut r = runner();
    sit(&mut r, "a", 0, 0);
    let before = r.host().settings();
    for bad in [
        TableSettings {
            buy_in: Some((0, 100)),
            ..before.clone()
        },
        TableSettings {
            buy_in: Some((300, 200)),
            ..before.clone()
        },
        TableSettings {
            buy_in: None,
            ..before.clone()
        },
        TableSettings {
            rules: TableRules::no_limit_holdem(4, 2),
            ..before.clone()
        },
    ] {
        let step = r.event(change(bad), 10);
        assert!(refused(&step));
        assert_eq!(r.host().settings(), before);
        assert_eq!(r.host().pending_settings(), None);
    }
}

#[test]
fn a_new_game_starts_with_the_next_hand() {
    let mut r = runner();
    sit(&mut r, "a", 0, 0);
    let step = sit(&mut r, "b", 1, 0);
    let t = deal(&mut r, step.wake);
    let plo = TableRules::pot_limit_omaha(1, 2);
    let step = r.event(
        Event::Change(Box::new(TableChange {
            game: "plo4".into(),
            rotation: vec![RotationGame {
                game: "plo4".into(),
                rules: plo,
                hands: 1,
            }],
            settings: r.host().settings(),
        })),
        t + 10,
    );
    assert!(!refused(&step));
    assert_eq!(
        r.host().host_view().hole_cards,
        2,
        "this hand stays Hold'em"
    );
    let step = play_out(&mut r, &["a", "b"], t + 20);
    // This hand's fair-deal result names its own game.
    let games: Vec<String> = step
        .actions
        .iter()
        .filter_map(|a| match a {
            Action::Send {
                update: RunnerUpdate::FairResult(f),
                ..
            } => Some(f.game.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(games, ["nlhe", "nlhe"]);
    assert_eq!(*r.host().table().rules(), plo);
    let step = r.event(Event::State, t + 30);
    let t = deal(&mut r, step.wake);
    assert_eq!(r.host().host_view().hole_cards, 4);
    play_out(&mut r, &["a", "b"], t + 10);
    assert_eq!(chips(&r), 200);
}

#[test]
fn a_change_waiting_for_the_next_hand_is_saved_and_restored() {
    let mut r = runner();
    sit(&mut r, "a", 0, 0);
    let step = sit(&mut r, "b", 1, 0);
    // A snapshot without one says nothing of it, as snapshots before there
    // were changes did, and loads.
    let json = serde_json::to_value(r.snapshot(1)).unwrap();
    assert!(json.get("pending").is_none());
    let json = json.to_string();
    let s: HostSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(
        TableHost::restore(&s, 2, |_| None)
            .unwrap()
            .pending_settings(),
        None
    );
    let t = deal(&mut r, step.wake);
    let new = bigger(&r);
    r.event(change(new.clone()), t + 10);
    let snap = r.snapshot(t + 20);
    let json = serde_json::to_string(&snap).unwrap();
    let back: HostSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(back, snap);
    let host = TableHost::restore(&back, t + 30, |_| None).unwrap();
    assert_eq!(host.pending_settings(), Some(&new));
    assert_eq!(host.snapshot(t + 30), snap);
    // Played on, the restored table takes them after the hand.
    let mut r = TableRunner::new(
        host,
        RunnerConfig {
            id: "t1".into(),
            ..RunnerConfig::default()
        },
    );
    r.event(cmd("a", Command::Join { name: "A".into() }), t + 40);
    r.event(cmd("b", Command::Join { name: "B".into() }), t + 40);
    play_out(&mut r, &["a", "b"], t + 50);
    assert_eq!(r.host().settings(), new);
    assert_eq!(chips(&r), 200);
}
