//! Qualities of a PLO starting hand, for testing ways of ranking them
//! (#369): how often it ends with the nuts, how connected it is, how many
//! of its two-card holdings are junk, its high cards, its pairs by rank and
//! its suits. [`hand_built_score`] combines them into one readable score.
//!
//! The nut hits are sampled: [`NutBoards`] keeps a pool of random rivers
//! with every two-card holding scored once, so a hand's nut hits and
//! equity cost fifteen table lookups per board.

use super::showdown::{RiverBoard, draw};
use crate::{
    holdem::cards::{Card, NUM_CARDS, NUM_HOLES, bit, card, hole_index, mask, rank, score, suit},
    rng::Rng,
};

/// Rank indexes (0 is a deuce, 12 an ace).
const JACK: u8 = 9;
const QUEEN: u8 = 10;
const KING: u8 = 11;
const ACE: u8 = 12;
const NINE: u8 = 7;
const SIX: u8 = 4;

/// What kind of made hand a score is, for splitting nut hits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Made {
    /// Two pair or less.
    Weak,
    /// Three of a kind, a full house or four of a kind.
    Set,
    Straight,
    /// A flush or a straight flush.
    Flush,
}

/// The lowest score of each kind of hand, to tell them apart.
#[derive(Clone, Copy, Debug)]
struct Thresholds {
    trips: u32,
    straight: u32,
    flush: u32,
    full_house: u32,
    straight_flush: u32,
}

impl Thresholds {
    fn new() -> Self {
        let s = |cards: &[(u8, u8)]| score(cards.iter().fold(0, |m, &(r, s)| m | bit(card(r, s))));
        Self {
            trips: s(&[(0, 0), (0, 1), (0, 2), (1, 0), (2, 1)]),
            straight: s(&[(ACE, 0), (0, 1), (1, 2), (2, 3), (3, 0)]),
            flush: s(&[(0, 0), (1, 0), (2, 0), (3, 0), (5, 0)]),
            full_house: s(&[(0, 0), (0, 1), (0, 2), (1, 0), (1, 1)]),
            straight_flush: s(&[(ACE, 0), (0, 0), (1, 0), (2, 0), (3, 0)]),
        }
    }

    fn made(&self, s: u32) -> Made {
        if s >= self.straight_flush || (s >= self.flush && s < self.full_house) {
            Made::Flush
        } else if s >= self.full_house || (s >= self.trips && s < self.straight) {
            Made::Set
        } else if s >= self.straight {
            Made::Straight
        } else {
            Made::Weak
        }
    }
}

/// How many two-card holdings may beat a hand that still counts as the
/// nuts: a straight flush or quads that only one or two exact holdings make
/// doesn't stop a hand being the nuts in practice.
pub const NUT_HOLDINGS: usize = 3;

/// The share of holdings that may beat a near-nut hand (as the
/// abstraction's [`NUT_BAND`](super::abstraction::NUT_BAND)).
pub const NEAR_SHARE: f64 = 0.03;

/// The best scores kept per board: enough for [`NEAR_SHARE`] of the 1,081
/// holdings a river leaves.
const TOP: usize = 40;

/// A random river: every two-card holding's place among the distinct
/// scores on it (compact, so a pool of boards stays in cache), and the best
/// [`TOP`] holdings' places.
#[derive(Clone, Debug)]
struct NutBoard {
    used: u64,
    /// By [`hole_index`]: the holding's place among `scores`, 0 for a
    /// holding using a board card.
    places: Box<[u16]>,
    /// The distinct scores, worst first, with 0 first.
    scores: Vec<u32>,
    /// Best first.
    top: [u16; TOP],
    holdings: usize,
}

impl NutBoard {
    /// How many holdings beat place `p`, up to [`TOP`].
    fn beaten_by(&self, p: u16) -> usize {
        self.top.partition_point(|&t| t > p)
    }

    /// The hand's best place: exactly two of its cards.
    #[inline]
    fn place(&self, hole: &[Card]) -> u16 {
        let mut best = 0;
        for i in 0..hole.len() {
            for j in i + 1..hole.len() {
                best = best.max(self.places[hole_index(hole[i], hole[j])]);
            }
        }
        best
    }
}

/// A pool of random rivers for sampling nut hits and equity.
#[derive(Clone, Debug)]
pub struct NutBoards {
    boards: Vec<NutBoard>,
    kinds: Thresholds,
}

impl NutBoards {
    /// `n` random rivers, with every two-card holding scored on each.
    pub fn new(n: usize, seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let boards = (0..n)
            .map(|_| {
                let mut used = 0u64;
                let board: [Card; 5] = std::array::from_fn(|_| draw(&mut used, &mut rng));
                let river = RiverBoard::new(&board);
                let mut raw = vec![0u32; NUM_HOLES];
                let mut holdings = 0;
                for hi in 1..NUM_CARDS as Card {
                    if used & bit(hi) != 0 {
                        continue;
                    }
                    for lo in 0..hi {
                        if used & bit(lo) == 0 {
                            raw[hole_index(hi, lo)] = river.pair_score(hi, lo);
                            holdings += 1;
                        }
                    }
                }
                let mut scores = raw.clone();
                scores.push(0);
                scores.sort_unstable();
                scores.dedup();
                let places: Box<[u16]> = raw
                    .iter()
                    .map(|s| scores.binary_search(s).expect("a score") as u16)
                    .collect();
                let mut sorted: Vec<u16> = places.to_vec();
                sorted.sort_unstable_by(|a, b| b.cmp(a));
                NutBoard {
                    used,
                    top: std::array::from_fn(|i| sorted[i]),
                    places,
                    scores,
                    holdings,
                }
            })
            .collect();
        Self {
            boards,
            kinds: Thresholds::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.boards.len()
    }

    pub fn is_empty(&self) -> bool {
        self.boards.is_empty()
    }

    /// The first `samples` boards from `start` on (wrapping) that don't use
    /// any of `hole`'s cards.
    fn around<'a>(
        &'a self,
        hole: &[Card],
        samples: usize,
        start: usize,
    ) -> impl Iterator<Item = &'a NutBoard> + 'a {
        let mine = mask(hole);
        let len = self.boards.len();
        (0..len)
            .map(move |i| &self.boards[(start + i) % len])
            .filter(move |b| b.used & mine == 0)
            .take(samples)
    }

    /// `hole`'s nut hits over `samples` rivers from the pool that don't use
    /// its cards, starting at `start`: the shares of rivers where it has the
    /// nuts (beaten by at most [`NUT_HOLDINGS`] two-card holdings; its own
    /// cards aren't taken out), the nuts by kind, and the near nuts.
    pub fn hits(&self, hole: &[Card], samples: usize, start: usize) -> NutHits {
        let mut h = NutHits::default();
        let mut n = 0usize;
        for b in self.around(hole, samples, start) {
            n += 1;
            let s = b.place(hole);
            let beaten = b.beaten_by(s);
            if beaten <= NUT_HOLDINGS {
                h.nuts += 1.0;
                match self.kinds.made(b.scores[s as usize]) {
                    Made::Flush => h.nut_flush += 1.0,
                    Made::Straight => h.nut_straight += 1.0,
                    Made::Set => h.nut_set += 1.0,
                    Made::Weak => {}
                }
            } else if (beaten as f64) < NEAR_SHARE * b.holdings as f64 {
                h.near += 1.0;
            }
        }
        let n = n.max(1) as f64;
        NutHits {
            nuts: h.nuts / n,
            nut_flush: h.nut_flush / n,
            nut_straight: h.nut_straight / n,
            nut_set: h.nut_set / n,
            near: h.near / n,
        }
    }

    /// `hole`'s equity against a random hand of the same size over
    /// `samples` rivers from the pool (ties count half).
    pub fn equity(&self, hole: &[Card], samples: usize, start: usize, rng: &mut Rng) -> f64 {
        let k = hole.len();
        let mine = mask(hole);
        let mut opp = [0 as Card; 6];
        let (mut total, mut n) = (0.0, 0usize);
        for b in self.around(hole, samples, start) {
            let mut used = b.used | mine;
            for c in opp.iter_mut().take(k) {
                *c = draw(&mut used, rng);
            }
            let (me, them) = (b.place(hole), b.place(&opp[..k]));
            total += match me.cmp(&them) {
                std::cmp::Ordering::Greater => 1.0,
                std::cmp::Ordering::Equal => 0.5,
                std::cmp::Ordering::Less => 0.0,
            };
            n += 1;
        }
        total / n.max(1) as f64
    }
}

/// Shares of rivers where a hand ends with the nuts, split by kind, and
/// with the near nuts.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NutHits {
    pub nuts: f64,
    pub nut_flush: f64,
    pub nut_straight: f64,
    /// Sets, full houses and quads (the rare nut trips or two pair count
    /// only in `nuts`).
    pub nut_set: f64,
    /// Not the nuts, but beaten by under [`NEAR_SHARE`] of holdings: the
    /// second-best hands that lose the big pots.
    pub near: f64,
}

/// A starting hand's qualities, without the sampled nut hits.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Shape {
    /// The average rank, 0 (all deuces) to 1 (all aces).
    pub high_cards: f64,
    /// Cards ten or higher.
    pub broadway: u8,
    /// Pairs (ranks held exactly twice) by band: aces to queens, jacks and
    /// tens, nines to sixes (the middle pairs that make non-nut sets),
    /// fives to deuces.
    pub high_pairs: u8,
    pub jt_pairs: u8,
    pub middle_pairs: u8,
    pub low_pairs: u8,
    /// A pair of aces.
    pub aces: bool,
    /// Ranks held three or more times.
    pub trips: u8,
    /// The longest run of consecutive ranks (an ace also plays low).
    pub longest_run: u8,
    /// Of the ten straights, how many the hand can make with two of its
    /// cards (at least two of its ranks in the straight's five).
    pub straights: u8,
    /// Of those, the straights to the ten or higher.
    pub high_straights: u8,
    /// The most of its ranks inside any five-rank window: 5 is a rundown of
    /// five, 4 a four-card rundown with at most one gap.
    pub best_window: u8,
    /// Of the fifteen two-card holdings, the junk ones: unpaired, neither
    /// card a jack or better, and either both six or lower (2-5, 3-6: only
    /// the low straights) or too far apart to make a straight together
    /// (2-7, 3-9).
    pub junk: u8,
    /// Suits with the ace and at least one more card (nut flush draws).
    pub nut_suits: u8,
    /// Suits topped by the king (no ace) with at least one more card.
    pub king_suits: u8,
    /// Suits with two or more cards.
    pub suited: u8,
    /// Suits with two or more cards, all nine or lower.
    pub low_suits: u8,
    /// Suits with four or more cards (they block their own flush).
    pub crowded: u8,
}

impl Shape {
    pub fn double_suited(&self) -> bool {
        self.suited >= 2
    }

    pub fn triple_suited(&self) -> bool {
        self.suited >= 3
    }
}

/// Whether two cards are a junk Hold'em holding (see [`Shape::junk`]).
pub fn junk_pair(a: Card, b: Card) -> bool {
    let (hi, lo) = (rank(a).max(rank(b)), rank(a).min(rank(b)));
    if hi == lo || hi >= JACK {
        return false;
    }
    hi <= SIX || hi - lo > 4
}

/// The qualities of a starting hand that need no sampling.
pub fn shape(hole: &[Card]) -> Shape {
    let mut s = Shape::default();
    let mut count = [0u8; 13];
    for &c in hole {
        count[rank(c) as usize] += 1;
    }
    let n = hole.len().max(1) as f64;
    s.high_cards = hole.iter().map(|&c| rank(c) as f64).sum::<f64>() / (12.0 * n);
    s.broadway = hole.iter().filter(|&&c| rank(c) >= 8).count() as u8;
    for (r, &k) in count.iter().enumerate() {
        let r = r as u8;
        if k >= 3 {
            s.trips += 1;
        } else if k == 2 {
            match r {
                QUEEN.. => s.high_pairs += 1,
                8..=9 => s.jt_pairs += 1,
                SIX..=NINE => s.middle_pairs += 1,
                _ => s.low_pairs += 1,
            }
        }
    }
    s.aces = count[ACE as usize] == 2;

    // Ranks as positions 0 (ace low) to 13 (ace high).
    let mut have = [false; 14];
    for (r, &k) in count.iter().enumerate() {
        if k > 0 {
            have[r + 1] = true;
        }
    }
    have[0] = have[13];
    let mut run = 0u8;
    for &h in &have {
        run = if h { run + 1 } else { 0 };
        s.longest_run = s.longest_run.max(run);
    }
    for lo in 0..10 {
        let inside = (lo..lo + 5).filter(|&i| have[i]).count() as u8;
        s.best_window = s.best_window.max(inside);
        if inside >= 2 {
            s.straights += 1;
            if lo + 4 >= 9 {
                s.high_straights += 1;
            }
        }
    }

    for i in 0..hole.len() {
        for j in i + 1..hole.len() {
            if junk_pair(hole[i], hole[j]) {
                s.junk += 1;
            }
        }
    }

    for st in 0..4 {
        let cards: Vec<u8> = hole
            .iter()
            .filter(|&&c| suit(c) == st)
            .map(|&c| rank(c))
            .collect();
        if cards.len() < 2 {
            continue;
        }
        s.suited += 1;
        let top = *cards.iter().max().expect("two cards");
        if top == ACE {
            s.nut_suits += 1;
        } else if top == KING {
            s.king_suits += 1;
        } else if top <= NINE {
            s.low_suits += 1;
        }
        if cards.len() >= 4 {
            s.crowded += 1;
        }
    }
    s
}

/// A starting hand's qualities: its shape and its sampled nut hits.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Qualities {
    pub shape: Shape,
    pub hits: NutHits,
}

impl Qualities {
    /// The qualities of `hole`, with nut hits over `samples` rivers of
    /// `boards` from `start`.
    pub fn of(hole: &[Card], boards: &NutBoards, samples: usize, start: usize) -> Self {
        Self {
            shape: shape(hole),
            hits: boards.hits(hole, samples, start),
        }
    }

    /// Names of [`Qualities::vector`]'s entries.
    pub const NAMES: [&'static str; 24] = [
        "nuts",
        "nut flush",
        "nut straight",
        "nut set/full+",
        "near nuts",
        "high cards",
        "broadway cards",
        "high pairs (QQ+)",
        "aces",
        "JJ/TT pairs",
        "middle pairs (99-66)",
        "low pairs (55-22)",
        "trips+",
        "longest run",
        "straights",
        "high straights",
        "best window",
        "junk combos",
        "nut suits",
        "king suits",
        "suits (2+ cards)",
        "double-suited",
        "low-only suits",
        "crowded suits (4+)",
    ];

    /// Every quality as a number, in [`Qualities::NAMES`] order.
    pub fn vector(&self) -> [f64; 24] {
        let s = &self.shape;
        let h = &self.hits;
        [
            h.nuts,
            h.nut_flush,
            h.nut_straight,
            h.nut_set,
            h.near,
            s.high_cards,
            s.broadway as f64,
            s.high_pairs as f64,
            s.aces as u8 as f64,
            s.jt_pairs as f64,
            s.middle_pairs as f64,
            s.low_pairs as f64,
            s.trips as f64,
            s.longest_run as f64,
            s.straights as f64,
            s.high_straights as f64,
            s.best_window as f64,
            s.junk as f64,
            s.nut_suits as f64,
            s.king_suits as f64,
            s.suited as f64,
            s.double_suited() as u8 as f64,
            s.low_suits as f64,
            s.crowded as f64,
        ]
    }
}

/// A hand-built score from the qualities, weights set by hand (not fitted):
/// higher cards are better; high pairs good and middle pairs bad; more
/// straights good; junk holdings bad; a nut suit good, low-only and crowded
/// suits bad; ending with the nuts good.
pub fn hand_built_score(q: &Qualities) -> f64 {
    let s = &q.shape;
    3.0 * q.hits.nuts + 1.0 * s.high_cards + 0.4 * s.high_pairs as f64 + 0.2 * s.aces as u8 as f64
        - 0.3 * s.middle_pairs as f64
        - 0.1 * s.low_pairs as f64
        - 0.4 * s.trips as f64
        + 0.05 * s.straights as f64
        - 0.05 * s.junk as f64
        + 0.3 * s.nut_suits as f64
        + 0.1 * s.king_suits as f64
        + 0.1 * s.suited.min(2) as f64
        - 0.1 * s.low_suits as f64
        - 0.2 * s.crowded as f64
}
