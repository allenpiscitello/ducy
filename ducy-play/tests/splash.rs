//! Splash pots: chips from the house in the main pot before the deal. They
//! belong to no seat, everyone dealt in can win them, they don't change what
//! anyone has to call, and they're raked with the pot.

use ducy::deck::{Card, Deck};
use ducy_play::{
    Action, BettingStructure, Deal, Event, Hand, HandResult, HiddenDeal, Rake, Table, TableRules,
    TableSeat, Variant, replay::replay_frames,
};

const BOARD: &str = "2c 7d 9h Jc 3s";

fn deal(holes: &[&str], board: &str) -> Deal {
    let hole_cards = holes.iter().map(|h| Deck::parse(h).unwrap()).collect();
    let board: Vec<Card> = board.split(' ').map(|c| Card::parse(c).unwrap()).collect();
    Deal::new(Variant::Holdem, hole_cards, board.try_into().unwrap()).unwrap()
}

fn check_down(hand: &mut Hand) {
    while let Some(legal) = hand.legal_actions() {
        hand.act(if legal.can_check {
            Action::Check
        } else {
            Action::Call
        })
        .unwrap();
    }
}

/// Every chip is somewhere: what the stacks put in plus the splash is in
/// the final stacks or the house's, each pot's awards are the pot less its
/// rake, and the payouts are the pots less the rake.
fn adds_up(r: &HandResult, start: &[u64], splash: u64) {
    assert_eq!(r.splash, splash);
    assert_eq!(
        r.final_stacks.iter().sum::<u64>() + r.house(),
        start.iter().sum::<u64>() + splash
    );
    let pots: u64 = r.pots.iter().map(|p| p.amount).sum();
    let pot_rake: u64 = r.pots.iter().map(|p| p.rake).sum();
    assert_eq!(r.payouts.iter().sum::<u64>(), pots - pot_rake);
    for p in &r.pots {
        assert_eq!(
            p.awards.iter().map(|a| a.amount).sum::<u64>(),
            p.amount - p.rake
        );
    }
    // The seats' share of the rake and the splash's make up the pots' rake
    // (no time here).
    assert_eq!(r.rake.iter().sum::<u64>() + r.splash_rake, pot_rake);
    for (i, (&end, &net)) in r.final_stacks.iter().zip(&r.net).enumerate() {
        assert_eq!(end as i64 - start[i] as i64, net);
    }
}

#[test]
fn everyone_folds_and_the_big_blind_takes_the_splash() {
    let rules = TableRules::no_limit_holdem(1, 2);
    let start = [100, 100, 100];
    let d = deal(&["As Ah", "Ks Kh", "Qs Qh"], BOARD);
    let mut hand = Hand::with_splash(rules, &start, 0, d, &[], 30).unwrap();
    assert_eq!(hand.events()[0], Event::Splash { amount: 30 });
    assert_eq!(hand.splash(), 30);
    assert_eq!(hand.pot(), 33);
    // The splash isn't a bet: the button still has 2 to call, and the
    // minimum raise is the usual one.
    let legal = hand.legal_actions().unwrap();
    assert_eq!(legal.seat, 0);
    assert_eq!(legal.call, Some(2));
    assert_eq!(legal.raise.unwrap().min_to, 4);
    hand.act(Action::Fold).unwrap();
    hand.act(Action::Fold).unwrap();
    let r = hand.result().unwrap().clone();
    assert_eq!(r.final_stacks, vec![100, 99, 131]);
    assert_eq!(r.net, vec![0, -1, 31]);
    assert_eq!(r.pots.len(), 1);
    assert_eq!(r.pots[0].amount, 33);
    assert!(!r.showdown);
    adds_up(&r, &start, 30);
}

#[test]
fn with_side_pots_the_splash_is_in_the_main_pot() {
    // Ann is all-in for 40; Bob and Cy put in 60 each. Ann's aces win the
    // main pot, splash and all; Bob's kings the side pot.
    let rules = TableRules::no_limit_holdem(1, 2);
    let start = [40, 100, 100];
    let d = deal(&["As Ah", "Ks Kh", "Qs Qh"], BOARD);
    let mut hand = Hand::with_splash(rules, &start, 2, d, &[], 30).unwrap();
    hand.act(Action::Raise(60)).unwrap(); // Cy, on the button
    hand.act(Action::AllIn).unwrap(); // Ann
    hand.act(Action::Call).unwrap(); // Bob
    check_down(&mut hand);
    let r = hand.result().unwrap().clone();
    let pots: Vec<(u64, Vec<usize>)> = r
        .pots
        .iter()
        .map(|p| (p.amount, p.eligible.clone()))
        .collect();
    assert_eq!(pots, vec![(150, vec![0, 1, 2]), (40, vec![1, 2])]);
    assert_eq!(r.final_stacks, vec![150, 80, 40]);
    adds_up(&r, &start, 30);
}

#[test]
fn the_splash_is_raked_with_the_pot() {
    // 5%, no cap: the seats put in 160 and the splash is 30, so the rake is
    // 9 (of 190). The splash's share is 1, the seats' 8.
    let rules = TableRules::no_limit_holdem(1, 2).with_rake(Rake {
        percent: 500,
        ..Rake::default()
    });
    let start = [40, 100, 100];
    let d = deal(&["As Ah", "Ks Kh", "Qs Qh"], BOARD);
    let mut hand = Hand::with_splash(rules, &start, 2, d, &[], 30).unwrap();
    hand.act(Action::Raise(60)).unwrap();
    hand.act(Action::AllIn).unwrap();
    hand.act(Action::Call).unwrap();
    check_down(&mut hand);
    let r = hand.result().unwrap().clone();
    assert_eq!(r.house(), 9);
    assert_eq!(r.splash_rake, 1);
    assert_eq!(r.rake.iter().sum::<u64>(), 8);
    adds_up(&r, &start, 30);

    // Under the usual cap.
    let rules = rules.with_rake(Rake {
        percent: 500,
        cap: 5,
        ..Rake::default()
    });
    let d = deal(&["As Ah", "Ks Kh", "Qs Qh"], BOARD);
    let mut hand = Hand::with_splash(rules, &start, 2, d, &[], 30).unwrap();
    hand.act(Action::Raise(60)).unwrap();
    hand.act(Action::AllIn).unwrap();
    hand.act(Action::Call).unwrap();
    check_down(&mut hand);
    let r = hand.result().unwrap().clone();
    assert_eq!(r.house(), 5);
    adds_up(&r, &start, 30);
}

#[test]
fn a_big_splash_raked_when_the_seats_put_in_little() {
    // Blinds 1/2 limped, a splash of 200, 10% rake: the rake (20, of 204)
    // is more than the seats put in; the splash pays it all.
    let rules = TableRules::no_limit_holdem(1, 2).with_rake(Rake {
        percent: 1000,
        ..Rake::default()
    });
    let start = [100, 100];
    let d = deal(&["As Ah", "Ks Kh"], BOARD);
    let mut hand = Hand::with_splash(rules, &start, 0, d, &[], 200).unwrap();
    hand.act(Action::Call).unwrap();
    check_down(&mut hand);
    let r = hand.result().unwrap().clone();
    assert_eq!(r.house(), 20);
    assert_eq!(r.splash_rake, 20);
    assert!(r.rake.is_empty());
    adds_up(&r, &start, 200);
}

#[test]
fn no_flop_no_drop_leaves_the_splash_whole() {
    let rules = TableRules::no_limit_holdem(1, 2).with_rake(Rake {
        percent: 500,
        no_flop: true,
        ..Rake::default()
    });
    let start = [100, 100, 100];
    let d = deal(&["As Ah", "Ks Kh", "Qs Qh"], BOARD);
    let mut hand = Hand::with_splash(rules, &start, 0, d, &[], 100).unwrap();
    hand.act(Action::Fold).unwrap();
    hand.act(Action::Fold).unwrap();
    let r = hand.result().unwrap().clone();
    assert_eq!(r.house(), 0);
    assert_eq!(r.final_stacks[2], 201);
    adds_up(&r, &start, 100);
}

#[test]
fn pot_limit_counts_the_splash() {
    // Heads-up 1/2 with a splash of 10: the button may raise to the pot,
    // 2 + (3 + 10) + 1 = 16.
    let rules = TableRules::no_limit_holdem(1, 2).with_structure(BettingStructure::PotLimit);
    let d = deal(&["As Ah", "Ks Kh"], BOARD);
    let hand = Hand::with_splash(rules, &[100, 100], 0, d, &[], 10).unwrap();
    assert_eq!(hand.legal_actions().unwrap().raise.unwrap().max_to, 16);
}

#[test]
fn a_split_main_pot_splits_the_splash() {
    // Both play the board.
    let rules = TableRules::no_limit_holdem(1, 2);
    let start = [100, 100];
    let d = deal(&["4s 5h", "4d 5c"], "Ac Kd Qh Jc Ts");
    let mut hand = Hand::with_splash(rules, &start, 0, d, &[], 50).unwrap();
    check_down(&mut hand);
    let r = hand.result().unwrap().clone();
    assert_eq!(r.final_stacks, vec![125, 125]);
    adds_up(&r, &start, 50);
}

#[test]
fn a_splash_is_saved_and_restored() {
    let rules = TableRules::no_limit_holdem(1, 2);
    let d = deal(&["As Ah", "Ks Kh", "Qs Qh"], BOARD);
    let mut hand = Hand::with_splash(rules, &[100, 100, 100], 0, d, &[], 30).unwrap();
    hand.act(Action::Call).unwrap();
    let back = Hand::restore(&hand.snapshot()).unwrap();
    assert_eq!(back.splash(), 30);
    assert_eq!(back.pot(), hand.pot());
    assert_eq!(back.events(), hand.events());

    // A hidden deal too.
    let dealer = HiddenDeal { players: 3 };
    let mut hand = Hand::with_dealer_splash(rules, &[100, 100, 100], 0, &dealer, &[], 30).unwrap();
    hand.act(Action::Call).unwrap();
    let back = Hand::restore(&hand.snapshot()).unwrap();
    assert_eq!(back.splash(), 30);
    assert_eq!(back.events(), hand.events());
}

#[test]
fn a_replay_shows_the_splash() {
    let rules = TableRules::no_limit_holdem(1, 2);
    let start = [100, 100, 100];
    let d = deal(&["As Ah", "Ks Kh", "Qs Qh"], BOARD);
    let mut hand = Hand::with_splash(rules, &start, 0, d, &[], 30).unwrap();
    hand.act(Action::Fold).unwrap();
    hand.act(Action::Fold).unwrap();
    let names: Vec<String> = ["Ann", "Bob", "Cy"].map(String::from).to_vec();
    let frames = replay_frames(hand.events(), &start, &names);
    assert_eq!(frames[1].text, "Splash pot: 30 added");
    assert_eq!(frames[1].pot, 30);
    let last = frames.last().unwrap();
    let stacks: Vec<u64> = last.seats.iter().map(|s| s.stack).collect();
    assert_eq!(stacks, hand.result().unwrap().final_stacks);
}

#[test]
fn a_table_splashes_the_next_hand_only() {
    let rules = TableRules::no_limit_holdem(1, 2);
    let seats = vec![
        TableSeat::human("Ann", "a"),
        TableSeat::human("Bob", "b"),
        TableSeat::human("Cy", "c"),
    ];
    let mut table = Table::new(rules, seats, 100, 7).unwrap();
    table.set_splash(40);
    assert_eq!(table.next_splash(), 40);
    table.new_hand().unwrap();
    assert_eq!(table.next_splash(), 0);
    let view = table.view(0);
    assert_eq!(view.splash, 40);
    assert_eq!(view.pot, 43);
    assert_eq!(view.events[0], Event::Splash { amount: 40 });
    // Saved and restored mid-hand, and with a splash waiting.
    table.set_splash(25);
    let mut table = Table::restore(&table.snapshot(), |_| None).unwrap();
    assert_eq!(table.next_splash(), 25);
    assert_eq!(table.view(0).splash, 40);
    while let Some(seat) = table.to_act() {
        table.act_default(seat).unwrap();
    }
    let total: u64 = (0..3).map(|s| table.view(s).seats[0].stack).sum();
    assert_eq!(total, 340);
    table.new_hand().unwrap();
    assert_eq!(table.view(0).splash, 25);
    while let Some(seat) = table.to_act() {
        table.act_default(seat).unwrap();
    }
    table.new_hand().unwrap();
    assert_eq!(table.view(0).splash, 0);
    assert!(
        !table
            .view(0)
            .events
            .iter()
            .any(|e| matches!(e, Event::Splash { .. }))
    );
}

#[cfg(feature = "serde")]
#[test]
fn the_splash_event_in_json() {
    let e = Event::Splash { amount: 30 };
    let json = serde_json::to_string(&e).unwrap();
    assert_eq!(json, r#"{"type":"splash","amount":30}"#);
    assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), e);
}
