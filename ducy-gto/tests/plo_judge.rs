//! The six-handed judge (#370): the spot suite's generation and scoring,
//! the multiway best-response probe on a toy bot, and the matches.

use std::sync::Arc;

use ducy_gto::{
    holdem::cards::{Card, NUM_CARDS, bit, from_ducy, mask, rank, suit},
    omaha::{abstraction::beaten_share, showdown::RiverBoard},
    sixmax::{
        judge::{
            self, Make, MatchSize, MatchSummary, ProbeConfig, ProbeSummary, Skewed, Style, Table,
        },
        plo_suite::{self, Family, Right},
    },
};
use ducy_play::{Action, Bot, Observation};

fn cards(d: ducy::deck::Deck) -> Vec<Card> {
    d.iter(false).map(from_ducy).collect()
}

/// Whether no two-card holding from the unseen cards beats `hole` on a
/// five-card board.
fn is_river_nuts(hole: &[Card], board: &[Card; 5]) -> bool {
    let river = RiverBoard::new(board);
    let mine = river.score(hole);
    let used = mask(hole) | mask(board);
    (1..NUM_CARDS as Card).all(|hi| {
        (0..hi).all(|lo| used & (bit(hi) | bit(lo)) != 0 || river.pair_score(hi, lo) <= mine)
    })
}

#[test]
fn the_suite_is_the_same_for_a_seed_and_its_spots_fit_their_families() {
    for k in [4, 6] {
        let spots = plo_suite::generate(k, 4, 7);
        assert_eq!(spots.len(), 4 * Family::ALL.len());
        if k == 4 {
            let again = plo_suite::generate(k, 4, 7);
            let texts =
                |s: &[plo_suite::Spot]| s.iter().map(|x| x.text.clone()).collect::<Vec<_>>();
            assert_eq!(texts(&spots), texts(&again));
            assert_ne!(texts(&spots), texts(&plo_suite::generate(k, 4, 8)));
        }
        for spot in &spots {
            let obs = spot.observation();
            let hole = cards(obs.hole_cards);
            let board: Vec<Card> = obs.board.iter().copied().map(from_ducy).collect();
            assert_eq!(hole.len(), k, "{}", spot.text);
            let facing_bet = obs.legal.can_fold;
            match spot.family {
                Family::RiverWeakFlushVsRaise => {
                    let full: [Card; 5] = board.clone().try_into().unwrap();
                    assert!(facing_bet);
                    // Two hole cards of the board's flush suit, and hands
                    // beating it.
                    let s = (0..4)
                        .find(|&s| board.iter().filter(|&&c| suit(c) == s).count() >= 3)
                        .unwrap();
                    assert_eq!(
                        hole.iter().filter(|&&c| suit(c) == s).count(),
                        2,
                        "{}",
                        spot.text
                    );
                    assert!(beaten_share(&hole, &full) >= 0.02);
                    // The big blind raised the hero's bet.
                    assert!(
                        obs.current_bet > obs.seats[obs.seat].street_bet
                            && obs.seats[obs.seat].street_bet > 0
                    );
                }
                Family::RiverNutsFacingBet | Family::RiverNutsCheckedTo => {
                    let full: [Card; 5] = board.clone().try_into().unwrap();
                    assert!(is_river_nuts(&hole, &full), "{}", spot.text);
                    assert_eq!(facing_bet, spot.family == Family::RiverNutsFacingBet);
                    if !facing_bet {
                        assert!(obs.legal.bet.is_some());
                    }
                }
                Family::RiverAirFacingBet => {
                    let full: [Card; 5] = board.clone().try_into().unwrap();
                    assert!(facing_bet && beaten_share(&hole, &full) >= plo_suite::AIR);
                }
                Family::FlopWrapNutDrawFacingBet => {
                    assert!(facing_bet && board.len() == 3);
                    // The ace of the two-tone suit and another one of it.
                    let s = (0..4)
                        .find(|&s| board.iter().filter(|&&c| suit(c) == s).count() == 2)
                        .unwrap();
                    assert!(
                        hole.iter().any(|&c| suit(c) == s && rank(c) == 12),
                        "{}",
                        spot.text
                    );
                    assert!(hole.iter().filter(|&&c| suit(c) == s).count() >= 2);
                }
                Family::FlopNutsFacingBet => {
                    assert!(facing_bet && board.len() == 3);
                }
                Family::PreflopJunkUtg => {
                    assert!(board.is_empty() && obs.seat == 3 && facing_bet);
                }
                Family::PreflopPremiumVsOpen => {
                    assert!(board.is_empty() && obs.seat == 0 && obs.current_bet > 2);
                }
            }
        }
    }
}

/// A bot that always takes one kind of action.
struct Always(fn(&Observation) -> Action);

impl Bot for Always {
    fn act(&mut self, obs: &Observation) -> Option<Action> {
        Some((self.0)(obs))
    }
}

fn make(f: fn(&Observation) -> Action) -> Make {
    Arc::new(move |_| Box::new(Always(f)) as Box<dyn Bot>)
}

fn folds(obs: &Observation) -> Action {
    if obs.legal.can_check {
        Action::Check
    } else {
        Action::Fold
    }
}

fn calls(obs: &Observation) -> Action {
    if obs.legal.can_check {
        Action::Check
    } else {
        Action::Call
    }
}

#[test]
fn the_suite_scores_the_right_play_per_family() {
    let spots = plo_suite::generate(5, 4, 3);
    let fold = plo_suite::score_bot(&make(folds), &spots, 2, 1);
    let call = plo_suite::score_bot(&make(calls), &spots, 2, 1);
    for (f, c) in fold.iter().zip(&call) {
        assert_eq!(f.spots, 4);
        match f.family.right() {
            Right::Fold => assert!(f.right == 1.0 && c.right == 0.0, "{}", f.family.name()),
            Right::Continue => assert!(f.right == 0.0 && c.right == 1.0, "{}", f.family.name()),
            // Checking isn't betting.
            Right::Bet => assert!(f.right == 0.0 && c.right == 0.0),
        }
    }
}

/// Calls or checks before the flop; after it checks and folds to any bet.
fn timid(obs: &Observation) -> Action {
    if obs.street == ducy_play::Street::Preflop {
        calls(obs)
    } else {
        folds(obs)
    }
}

#[test]
fn the_probe_finds_the_bets_a_timid_bot_misses() {
    let table = Table {
        rules: plo_suite::rules(4),
        stack: 200,
    };
    let config = ProbeConfig {
        particles: 4,
        rollouts: 2,
        ..ProbeConfig::default()
    };
    let hands = judge::probe(&make(timid), table, 12, 5, 3, config);
    let s = ProbeSummary::of(&hands, 2);
    // Every hand sees a flop six-handed, the bot checks it, and a bet wins
    // the 12-chip pot at once: +10 chips where checking it down wins about
    // a sixth of the time (+10) and loses the 2 chips in otherwise, about
    // 0. So the probe bets nearly every flop and gains about 5 BB a hand.
    assert_eq!(s.decisions[1], 12);
    assert!(s.changed[1] >= 75.0, "{s:?}");
    assert!(s.gain_by_street[1].mean > 300.0, "{s:?}");
    assert!(s.played.mean > 200.0, "{s:?}");
    assert!(
        hands
            .iter()
            .all(|h| h.decisions.iter().all(|d| d.gain >= 0.0)),
        "{hands:?}"
    );
    // The same run for the same seed, whatever the thread count.
    let again = judge::probe(&make(timid), table, 12, 5, 1, config);
    assert_eq!(format!("{hands:?}"), format!("{again:?}"));
}

#[test]
fn the_probe_only_picks_on_its_streets() {
    let table = Table {
        rules: plo_suite::rules(4),
        stack: 200,
    };
    let config = ProbeConfig {
        particles: 4,
        rollouts: 3,
        ..ProbeConfig::default()
    };
    let hands = judge::probe(&make(folds), table, 18, 9, 3, config);
    let s = ProbeSummary::of(&hands, 2);
    // Everyone folds to the big blind: no flop, nothing probed.
    assert_eq!(s.decisions.iter().sum::<usize>(), 0);
    assert_eq!(s.gain.mean, 0.0);
}

#[test]
fn matches_are_the_same_for_any_thread_count_and_rotate_seats() {
    let table = Table {
        rules: plo_suite::rules(4),
        stack: 200,
    };
    let bot = make(calls);
    let field = vec![bot.clone(), Skewed::make(make(calls), Style::Aggressive)];
    let one = judge::play_match(
        &bot,
        &field,
        table,
        MatchSize {
            deals: 9,
            seed: 4,
            threads: 1,
        },
    );
    let three = judge::play_match(
        &bot,
        &field,
        table,
        MatchSize {
            deals: 9,
            seed: 4,
            threads: 3,
        },
    );
    assert_eq!(format!("{one:?}"), format!("{three:?}"));
    let s = MatchSummary::of(&one, 2);
    assert_eq!(s.deals, 9);
    // The parts by street add up to the whole.
    let parts: f64 = s.by_street.iter().map(|r| r.mean).sum();
    assert!((parts - s.overall.mean).abs() < 1e-6);
    // Six copies of a calling station against each other: every hand sees
    // a flop, and every seat plays (VPIP 100%, the big blind included when
    // someone raised, else by checking: 0).
    assert!(s.vpip[0] == 100.0 && s.pfr[0] < 100.0);
}

#[test]
fn a_tight_copy_folds_some_of_its_calls() {
    let spots = plo_suite::generate(4, 8, 11);
    let facing: Vec<_> = spots
        .iter()
        .filter(|s| s.observation().legal.can_fold)
        .collect();
    let tight = Skewed::make(make(calls), Style::Tight);
    let mut folded = 0;
    let mut n = 0;
    for (i, spot) in facing.iter().enumerate() {
        for j in 0..50 {
            let mut bot = tight(i as u64 * 1000 + j);
            n += 1;
            if bot.act(&spot.observation()) == Some(Action::Fold) {
                folded += 1;
            }
        }
    }
    let share = folded as f64 / n as f64;
    assert!((share - judge::SKEW).abs() < 0.04, "{share}");
}
