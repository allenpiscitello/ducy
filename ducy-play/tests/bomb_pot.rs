//! Bomb pots: everyone antes, there's no preflop betting, and the hand starts
//! on the flop. On a double board a second board is dealt alongside the
//! first, and each pot is split between the best hand on each.

use ducy::deck::{Card, Deck};
use ducy_play::{
    Action, BombPots, Bot, Deal, Event, Hand, Observation, PlayError, Street, Table, TableRules,
    TableSeat, Variant,
};

/// Bets the minimum when it can, otherwise checks or calls.
struct MinBettor;

impl Bot for MinBettor {
    fn act(&mut self, obs: &Observation) -> Option<Action> {
        let legal = &obs.legal;
        Some(match (legal.bet, legal.raise) {
            (Some(r), _) => Action::Bet(r.min_to),
            _ if legal.can_check => Action::Check,
            _ => Action::Call,
        })
    }
}

fn card(s: &str) -> Card {
    Card::parse(s).unwrap()
}

fn cards(s: &str) -> Vec<Card> {
    s.split_whitespace().map(card).collect()
}

fn deck(s: &str) -> Deck {
    let mut d = Deck::empty();
    for c in cards(s) {
        d |= c;
    }
    d
}

/// Three players at PLO. Aces win the first board; the second board's king
/// gives the kings trips.
fn deal() -> Deal {
    let board: [Card; 5] = cards("2c 7d 9h Jc 3s").try_into().unwrap();
    Deal::new(
        Variant::Omaha { hole_cards: 4 },
        vec![
            deck("As Ah Qd 6h"),
            deck("Ks Kh 6c 6d"),
            deck("Qs Qh 8d 8c"),
        ],
        board,
    )
    .unwrap()
    .with_rest(cards("Kd 4c 5d 8s Tc"))
    .unwrap()
}

fn bomb(double_board: bool) -> Hand {
    let rules = TableRules::pot_limit_omaha(2, 5).bomb_pot(5, double_board);
    Hand::new(rules, &[500, 500, 500], 0, deal()).unwrap()
}

#[test]
fn everyone_antes_and_it_starts_on_the_flop() {
    let hand = bomb(false);
    let events = hand.events();
    assert_eq!(
        &events[..3],
        &[
            Event::Ante { seat: 0, amount: 5 },
            Event::Ante { seat: 1, amount: 5 },
            Event::Ante { seat: 2, amount: 5 },
        ]
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::SmallBlind { .. } | Event::BigBlind { .. })),
        "no blinds"
    );
    assert_eq!(hand.street(), Street::Flop);
    assert_eq!(hand.board(), cards("2c 7d 9h"));
    assert_eq!(hand.pot(), 15);
    // First to act is left of the button, and may check or bet from the big blind up.
    let legal = hand.legal_actions().unwrap();
    assert_eq!(legal.seat, 1);
    assert!(legal.can_check);
    assert_eq!(legal.bet.unwrap().min_to, 5);
    assert!(hand.second_board().is_empty(), "one board");
}

#[test]
fn a_double_board_deals_both_boards_and_splits_the_pot_between_them() {
    let mut hand = bomb(true);
    assert_eq!(hand.second_board(), cards("Kd 4c 5d"));
    assert!(hand.events().contains(&Event::SecondBoard {
        cards: cards("Kd 4c 5d")
    }));
    for _ in 0..3 {
        hand.act(Action::Check).unwrap();
    }
    assert_eq!(hand.street(), Street::Turn);
    assert_eq!(hand.second_board(), cards("Kd 4c 5d 8s"));
    while !hand.is_complete() {
        hand.act(Action::Check).unwrap();
    }
    assert_eq!(hand.second_board(), cards("Kd 4c 5d 8s Tc"));
    let r = hand.result().unwrap();
    assert!(r.showdown);
    // Aces take the first board's half (and the odd chip), kings the second's.
    assert_eq!(r.payouts, vec![8, 7, 0]);
}

#[test]
fn betting_works_as_usual_from_the_flop() {
    let mut hand = bomb(true);
    hand.act(Action::Bet(15)).unwrap();
    hand.act(Action::Fold).unwrap();
    hand.act(Action::Fold).unwrap();
    let r = hand.result().unwrap();
    assert!(!r.showdown);
    assert_eq!(r.payouts, vec![0, 30, 0]);
}

#[test]
fn a_saved_bomb_pot_restores() {
    let mut hand = bomb(true);
    hand.act(Action::Bet(10)).unwrap();
    hand.act(Action::Call).unwrap();
    let restored = Hand::restore(&hand.snapshot()).unwrap();
    assert_eq!(restored.events(), hand.events());
    assert_eq!(restored.second_board(), hand.second_board());
    assert_eq!(restored.to_act(), hand.to_act());
}

#[test]
fn a_bomb_pot_needs_an_ante() {
    let rules = TableRules::pot_limit_omaha(2, 5).bomb_pot(0, false);
    assert_eq!(
        Hand::new(rules, &[500, 500, 500], 0, deal()).err(),
        Some(PlayError::InvalidSetup)
    );
}

/// Three bots at PLO 2/5 with a $5 bomb pot on two boards every third hand.
fn bomb_table() -> Table {
    let seats = (0..3)
        .map(|i| TableSeat::with_bot(format!("Bot {i}"), format!("b{i}"), Box::new(MinBettor)))
        .collect();
    let mut table = Table::new(TableRules::pot_limit_omaha(2, 5), seats, 500, 9).unwrap();
    table
        .set_bomb_pots(Some(BombPots {
            every: 3,
            ante: 5,
            double_board: true,
            button: false,
        }))
        .unwrap();
    table
}

#[test]
fn a_table_deals_a_bomb_pot_every_few_hands() {
    let mut table = bomb_table();
    for n in 1..=9u64 {
        table.new_hand().unwrap();
        let view = table.view(0);
        let bomb = n % 3 == 0;
        assert_eq!(view.bomb_pot, bomb, "hand {n}");
        let hand = table.hand().unwrap();
        let blinds = hand
            .events()
            .iter()
            .any(|e| matches!(e, Event::SmallBlind { .. } | Event::BigBlind { .. }));
        assert_eq!(blinds, !bomb, "hand {n}: blinds only in normal hands");
        if bomb {
            assert!(hand.events().contains(&Event::Ante { seat: 0, amount: 5 }));
            assert_eq!(hand.street(), Street::Flop);
            assert_eq!(view.second_board.len(), 3, "both flops");
        } else {
            assert_eq!(hand.street(), Street::Preflop);
        }
        while table.advance().unwrap() {}
        assert_eq!(
            (0..3).map(|s| table.stack(s)).sum::<u64>(),
            1500,
            "no chips lost"
        );
    }
}

#[test]
fn bomb_pots_need_an_interval_and_an_ante_and_are_saved() {
    let mut table = bomb_table();
    let bad = |every, ante| {
        Some(BombPots {
            every,
            ante,
            double_board: false,
            button: false,
        })
    };
    assert_eq!(table.set_bomb_pots(bad(0, 5)), Err(PlayError::InvalidSetup));
    assert_eq!(
        table.set_bomb_pots(bad(25, 0)),
        Err(PlayError::InvalidSetup)
    );
    let snap = table.snapshot();
    let restored = Table::restore(&snap, |_| Some(Box::new(MinBettor) as Box<dyn Bot>)).unwrap();
    assert_eq!(restored.bomb_pots(), table.bomb_pots());
    table.set_bomb_pots(None).unwrap();
    assert_eq!(table.bomb_pots(), None);
}

/// `n` bots at PLO 2/5 with the bomb pot button and a $5 ante.
fn button_table(n: usize) -> Table {
    let seats = (0..n)
        .map(|i| TableSeat::with_bot(format!("Bot {i}"), format!("b{i}"), Box::new(MinBettor)))
        .collect();
    let mut table = Table::new(TableRules::pot_limit_omaha(2, 5), seats, 500, 9).unwrap();
    table
        .set_bomb_pots(Some(BombPots {
            every: 0,
            ante: 5,
            double_board: true,
            button: true,
        }))
        .unwrap();
    table
}

/// Deals and plays the next hand: (the dealer's seat, the bomb pot button's
/// seat, whether it was a bomb pot).
fn play(table: &mut Table) -> (usize, usize, bool) {
    table.new_hand().unwrap();
    let v = table.view(0);
    let out = (table.button(), table.bomb_button().unwrap(), v.bomb_pot);
    assert_eq!(
        v.bomb_button,
        table.bomb_button(),
        "seat 0 sees seats as they are"
    );
    while table.advance().unwrap() {}
    out
}

#[test]
fn the_bomb_pot_button_meets_the_dealer_button() {
    let mut table = button_table(4);
    // The preview knows the dealer stays after a bomb pot.
    let mut first = button_table(4);
    play(&mut first);
    assert_eq!(first.next_positions().map(|(button, _, _)| button), Some(0));
    let hands: Vec<(usize, usize, bool)> = (0..9).map(|_| play(&mut table)).collect();
    assert_eq!(
        hands,
        vec![
            // It starts on the dealer: a bomb pot.
            (0, 0, true),
            // The dealer stays; the bomb pot button moves back one.
            (0, 3, false),
            (1, 3, false),
            (2, 3, false),
            // They meet again.
            (3, 3, true),
            (3, 2, false),
            (0, 2, false),
            (1, 2, false),
            (2, 2, true),
        ]
    );
    assert_eq!(
        (0..4).map(|s| table.stack(s)).sum::<u64>(),
        2000,
        "no chips lost"
    );
}

#[test]
fn heads_up_every_other_hand_is_a_bomb_pot() {
    let mut table = button_table(2);
    let bombs: Vec<bool> = (0..6).map(|_| play(&mut table).2).collect();
    assert_eq!(bombs, vec![true, false, true, false, true, false]);
}

#[test]
fn when_its_holder_leaves_the_bomb_pot_button_moves_back() {
    // Right after a bomb pot: it moves back past the empty seat.
    let mut table = button_table(4);
    assert_eq!(play(&mut table), (0, 0, true));
    *table.seat_mut(3) = TableSeat::empty();
    assert_eq!(play(&mut table), (0, 2, false));
    assert_eq!(play(&mut table), (1, 2, false));
    assert_eq!(play(&mut table), (2, 2, true));

    // Later on: the holder goes, and it moves back one player.
    let mut table = button_table(4);
    play(&mut table);
    assert_eq!(play(&mut table), (0, 3, false));
    *table.seat_mut(3) = TableSeat::empty();
    assert_eq!(play(&mut table), (1, 2, false));
    assert_eq!(play(&mut table), (2, 2, true));
}

#[test]
fn the_bomb_pot_button_is_saved_and_needs_an_ante() {
    let mut table = button_table(4);
    play(&mut table);
    let snap = table.snapshot();
    let mut restored =
        Table::restore(&snap, |_| Some(Box::new(MinBettor) as Box<dyn Bot>)).unwrap();
    assert_eq!(restored.bomb_button(), Some(0));
    // The restored table goes on where it left off: the dealer stays.
    assert_eq!(play(&mut restored), (0, 3, false));
    assert_eq!(play(&mut table), (0, 3, false));

    let no_ante = Some(BombPots {
        every: 0,
        ante: 0,
        double_board: true,
        button: true,
    });
    assert_eq!(table.set_bomb_pots(no_ante), Err(PlayError::InvalidSetup));
    // Turned off, there's no bomb pot button, and the dealer moves as usual.
    table.set_bomb_pots(None).unwrap();
    assert_eq!(table.bomb_button(), None);
    table.new_hand().unwrap();
    assert!(!table.view(0).bomb_pot);
    assert_eq!(table.view(0).bomb_button, None);
}
