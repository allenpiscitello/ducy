//! A heads-up PLO blueprint playing itself, valued exactly (#369, #377).
//!
//! Given the cards, a hand's value is its expectation over both players'
//! mixed strategies: the betting tree is walked with the blueprint's
//! probabilities ([`expected`]), so the only noise left is the cards. A
//! starting hand's value ([`fixed_hand_value`]) averages that over random
//! opponents and boards, each deal played from both seats.

use super::{
    abstraction::PloAbstraction,
    showdown::{Estimate, RiverBoard, draw},
};
use crate::{
    holdem::{
        blueprint::Blueprint,
        cards::{Card, mask},
        hunl::{BettingTree, Buckets, HunlConfig},
    },
    rng::Rng,
};

/// Player 0's (the button's) expected chips at `node`, both players playing
/// the blueprint's mixed strategy with these buckets; `showdown` is player
/// 0's result at showdown (1, 0 or -1). With `deep`, an all-in on the tree
/// gets `deep` chips each in: the blueprint played with deeper stacks than
/// it was trained for, as [`PloGtoBot`](super::bot::PloGtoBot) plays when
/// its tree is all-in (approximate).
pub fn expected(
    tree: &BettingTree,
    bp: &Blueprint,
    node: u32,
    buckets: &[[u16; 4]; 2],
    showdown: f64,
    deep: Option<u64>,
) -> f64 {
    let n = &tree.nodes[node as usize];
    let b = &n.betting;
    if b.is_over() {
        return match b.folded {
            Some(0) => -(b.contributed[0] as f64),
            Some(_) => b.contributed[1] as f64,
            None => match deep {
                Some(stack) if b.stack == [0, 0] => showdown * stack as f64,
                _ => showdown * b.contributed[0].min(b.contributed[1]) as f64,
            },
        };
    }
    let probs = bp.probs(node, buckets[b.to_act][b.street]);
    let mut total = 0.0;
    for (&child, p) in n.children.iter().zip(probs) {
        if p > 0.0 {
            total += p * expected(tree, bp, child, buckets, showdown, deep);
        }
    }
    total
}

/// A starting hand's value in big blinds per hand: from the button, from
/// the big blind, and the two averaged.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HandValue {
    pub button: Estimate,
    pub big_blind: Estimate,
    pub both: Estimate,
}

/// `hole`'s value when the blueprint (`bp` on `tree`, trained for `config`
/// with `cards`) plays it against itself: `deals` random opponent hands and
/// boards, each played with `hole` on the button and in the big blind.
/// `deep` as in [`expected`].
#[allow(clippy::too_many_arguments)]
pub fn fixed_hand_value(
    cards: &PloAbstraction,
    bp: &Blueprint,
    tree: &BettingTree,
    config: &HunlConfig,
    hole: &[Card],
    deals: usize,
    seed: u64,
    deep: Option<u64>,
) -> HandValue {
    let k = hole.len();
    let mut rng = Rng::new(seed);
    let big = config.big_blind as f64;
    let mut sums = [[0.0f64; 2]; 3];
    let mut opp = [0 as Card; 6];
    for _ in 0..deals {
        let mut used = mask(hole);
        for c in opp.iter_mut().take(k) {
            *c = draw(&mut used, &mut rng);
        }
        let board: [Card; 5] = std::array::from_fn(|_| draw(&mut used, &mut rng));
        let buckets = cards.deal_buckets([hole, &opp[..k]], &board);
        let river = RiverBoard::new(&board);
        let sd = river.score(hole).cmp(&river.score(&opp[..k])) as i8 as f64;
        let button = expected(tree, bp, 0, &buckets, sd, deep) / big;
        let swapped = [buckets[1], buckets[0]];
        let big_blind = -expected(tree, bp, 0, &swapped, -sd, deep) / big;
        for (s, x) in sums
            .iter_mut()
            .zip([button, big_blind, (button + big_blind) / 2.0])
        {
            s[0] += x;
            s[1] += x * x;
        }
    }
    let n = deals.max(1) as f64;
    let est = |s: [f64; 2]| {
        let mean = s[0] / n;
        let var = (s[1] / n - mean * mean).max(0.0) * n / (n - 1.0).max(1.0);
        Estimate {
            mean,
            std_error: (var / n).sqrt(),
        }
    };
    HandValue {
        button: est(sums[0]),
        big_blind: est(sums[1]),
        both: est(sums[2]),
    }
}
