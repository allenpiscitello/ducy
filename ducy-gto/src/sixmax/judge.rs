//! A judge for six-handed bots (#370): the measurements the report card
//! (`examples/plo_report.rs`) is built from. Any bot that plays a real
//! six-handed table can be judged; the report card uses it for pot-limit
//! Omaha with four, five or six hole cards.
//!
//! - [`play_match`]: seat-rotated duplicate matches. Each deal is played six
//!   times, the measured bot in each seat in turn with the same cards, the
//!   same board and the same opponents in the other seats, so the card luck
//!   of a deal mostly cancels across its six hands. [`MatchSummary`] gives
//!   bb/100 with 95% intervals overall, by position and by the street the
//!   hand ended on, and the interval the same hands would have had without
//!   the rotation (each hand counted as its own deal), so the gain shows.
//! - [`Skewed`]: a bot with a flaw, for a field to exploit: loose, tight,
//!   aggressive or passive at every decision (a share of the probability
//!   moved one way).
//! - [`probe`]: a multiway local best response (LBR), the heads-up idea
//!   (`holdem::lbr`) at a six-handed table: at one seat, at chosen streets,
//!   a player that knows the bot's strategy tries each action of a short
//!   menu by sampled rollouts and takes the best; the other five seats and
//!   the probe itself at every other decision play the bot. How much the
//!   probe gains over the bot's own choice is the leak, by street and seat.
//!   See [`probe`] for what is cheap about it.

use std::{sync::Arc, thread};

use ducy::deck::{Card, Deck};
use ducy_play::{
    Action, Bot, Deal, Event, Hand, LegalActions, Observation, Street, TableRules, fallback_action,
};

use crate::Rng;

/// Seats at the table.
pub const SEATS: usize = 6;
/// Positions by seats after the button.
pub const POSITIONS: [&str; SEATS] = ["BTN", "SB", "BB", "UTG", "HJ", "CO"];
/// Streets, for the street a hand ended on and the street of a decision.
pub const STREETS: [&str; 4] = ["preflop", "flop", "turn", "river"];

/// Makes a fresh bot from a seed. Every hand gets fresh bots, so nothing
/// carries over from one hand to the next.
pub type Make = Arc<dyn Fn(u64) -> Box<dyn Bot> + Send + Sync>;

/// A small deterministic mixer: splitmix64.
pub fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// `k` of the `n` bots in a field for deal `d`, as indices: all different
/// when the field has `k` or more, else drawn with repeats. As
/// `sixmax_match`.
pub fn lineup(d: u64, k: usize, n: usize) -> Vec<usize> {
    let mut pool: Vec<usize> = (0..n).collect();
    let mut out = Vec::with_capacity(k);
    let mut x = d.wrapping_mul(0x2545_f491_4f6c_dd1d) ^ 0x5eed;
    for _ in 0..k {
        x = mix(x);
        let i = (x % pool.len() as u64) as usize;
        out.push(if n >= k { pool.swap_remove(i) } else { pool[i] });
    }
    out
}

/// The street a street number names (0 preflop to 3 river).
fn street_index(s: Street) -> usize {
    match s {
        Street::Preflop => 0,
        Street::Flop => 1,
        Street::Turn => 2,
        Street::River => 3,
    }
}

/// The last street dealt in a hand: where it ended (a hand all-in before
/// the river is dealt out to the river, and counts there).
pub fn ended_on(hand: &Hand) -> usize {
    hand.events()
        .iter()
        .filter_map(|e| match e {
            Event::Board { street, .. } => Some(street_index(*street)),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// Whether `seat` put chips in voluntarily before the flop, and whether it
/// raised there.
pub fn preflop_play(hand: &Hand, seat: usize) -> (bool, bool) {
    let (mut vpip, mut pfr) = (false, false);
    for e in hand.events() {
        match e {
            Event::Board { .. } => break,
            Event::Call { seat: s, .. } if *s == seat => vpip = true,
            Event::Bet { seat: s, .. } | Event::Raise { seat: s, .. } if *s == seat => {
                vpip = true;
                pfr = true;
            }
            _ => {}
        }
    }
    (vpip, pfr)
}

/// A table's game and stakes.
#[derive(Clone, Copy, Debug)]
pub struct Table {
    pub rules: TableRules,
    /// Every seat starts every hand with this many chips.
    pub stack: u64,
}

/// How big a match is.
#[derive(Clone, Copy, Debug)]
pub struct MatchSize {
    pub deals: u64,
    pub seed: u64,
    pub threads: usize,
}

/// One deal played from each seat, by the measured bot's position.
#[derive(Clone, Debug, Default)]
pub struct DealRecord {
    /// The measured bot's chips at each position.
    pub chips: [i64; SEATS],
    /// The measured bot's chips over the six hands by the street each hand
    /// ended on.
    pub by_street: [i64; 4],
    /// Its chips by the street each hand ended on, at each position.
    pub by_position_street: [[i64; 4]; SEATS],
    pub vpip: [bool; SEATS],
    pub pfr: [bool; SEATS],
    /// Its decisions the engine refused (played as check or fold instead).
    pub fallbacks: u32,
}

/// Plays deal `d`: the measured bot once from each seat, the other seats
/// from `field` as `sixmax_match` seats them.
pub fn play_deal(make: &Make, field: &[Make], table: Table, d: u64, seed: u64) -> DealRecord {
    let rules = table.rules;
    let deal = Deal::random(rules.variant, SEATS, Some(seed.wrapping_add(d))).expect("deal");
    let button = (d as usize) % SEATS;
    let opponents = lineup(d ^ seed, SEATS - 1, field.len());
    let mut r = DealRecord::default();
    for hero in 0..SEATS {
        let mut bots: Vec<Box<dyn Bot>> = Vec::with_capacity(SEATS);
        let mut o = 0;
        for seat in 0..SEATS {
            // Each seat's random draws are the same in all six hands,
            // whoever sits there.
            let s = mix(seed ^ (d << 8) ^ seat as u64);
            if seat == hero {
                bots.push(make(s));
            } else {
                bots.push(field[opponents[o]](s));
                o += 1;
            }
        }
        let mut hand = Hand::new(rules, &[table.stack; SEATS], button, deal.clone()).expect("hand");
        let mut seated: Vec<&mut dyn Bot> =
            bots.iter_mut().map(|b| &mut **b as &mut dyn Bot).collect();
        let outcome = ducy_play::play_hand(&mut hand, &mut seated).expect("play");
        let position = (hero + SEATS - button) % SEATS;
        let net = outcome.result.net[hero];
        let street = ended_on(&hand);
        r.chips[position] += net;
        r.by_street[street] += net;
        r.by_position_street[position][street] += net;
        (r.vpip[position], r.pfr[position]) = preflop_play(&hand, hero);
        r.fallbacks += outcome.fallbacks[hero];
    }
    r
}

/// Plays `size.deals` deals on `size.threads` threads; the records come
/// back in deal order, the same for any thread count.
pub fn play_match(make: &Make, field: &[Make], table: Table, size: MatchSize) -> Vec<DealRecord> {
    let threads = size.threads.max(1) as u64;
    let chunks: Vec<Vec<DealRecord>> = thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                scope.spawn(move || {
                    (t..size.deals)
                        .step_by(threads as usize)
                        .map(|d| play_deal(make, field, table, d, size.seed))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("thread"))
            .collect()
    });
    let mut rows: Vec<Option<DealRecord>> = vec![None; size.deals as usize];
    for (t, chunk) in chunks.into_iter().enumerate() {
        for (i, r) in chunk.into_iter().enumerate() {
            rows[t + i * threads as usize] = Some(r);
        }
    }
    rows.into_iter().map(|r| r.expect("every deal")).collect()
}

/// A mean and its 95% interval (± half-width).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rate {
    pub mean: f64,
    pub ci: f64,
    /// Samples it was measured from.
    pub n: usize,
}

impl Rate {
    /// From samples, each scaled by `scale`: mean ± 1.96 standard errors.
    pub fn of(samples: impl IntoIterator<Item = f64>, scale: f64) -> Self {
        let xs: Vec<f64> = samples.into_iter().map(|x| x * scale).collect();
        let n = xs.len();
        if n == 0 {
            return Self {
                mean: 0.0,
                ci: 0.0,
                n,
            };
        }
        let mean = xs.iter().sum::<f64>() / n as f64;
        let var = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n as f64 - 1.0).max(1.0);
        Self {
            mean,
            ci: 1.96 * (var / n as f64).sqrt(),
            n,
        }
    }

    /// `12.3 ± 4.5`.
    pub fn show(&self) -> String {
        format!("{:+.1} ± {:.1}", self.mean, self.ci)
    }
}

/// A match's numbers, in bb/100.
#[derive(Clone, Debug)]
pub struct MatchSummary {
    pub deals: usize,
    /// Overall, from per-deal totals (seat-rotated duplicate).
    pub overall: Rate,
    /// The same hands, each counted as its own deal: the interval a match
    /// without the rotation would have had with as many hands.
    pub unrotated: Rate,
    pub by_position: [Rate; SEATS],
    /// By the street the hand ended on: parts that add up to `overall`.
    pub by_street: [Rate; 4],
    pub by_position_street: [[f64; 4]; SEATS],
    /// VPIP and PFR by position, in percent.
    pub vpip: [f64; SEATS],
    pub pfr: [f64; SEATS],
    pub fallbacks: u64,
}

impl MatchSummary {
    pub fn of(records: &[DealRecord], big_blind: u64) -> Self {
        let bb = big_blind as f64;
        let per_hand = 100.0 / bb;
        let six = SEATS as f64;
        let overall = Rate::of(
            records.iter().map(|r| r.chips.iter().sum::<i64>() as f64),
            per_hand / six,
        );
        let unrotated = Rate::of(
            records
                .iter()
                .flat_map(|r| r.chips.iter().map(|&c| c as f64)),
            per_hand,
        );
        let by_position =
            std::array::from_fn(|p| Rate::of(records.iter().map(|r| r.chips[p] as f64), per_hand));
        let by_street = std::array::from_fn(|s| {
            Rate::of(
                records.iter().map(|r| r.by_street[s] as f64),
                per_hand / six,
            )
        });
        let n = records.len().max(1) as f64;
        let by_position_street = std::array::from_fn(|p| {
            std::array::from_fn(|s| {
                records
                    .iter()
                    .map(|r| r.by_position_street[p][s] as f64)
                    .sum::<f64>()
                    / n
                    * per_hand
            })
        });
        let share = |f: &dyn Fn(&DealRecord) -> bool| {
            100.0 * records.iter().filter(|r| f(r)).count() as f64 / n
        };
        Self {
            deals: records.len(),
            overall,
            unrotated,
            by_position,
            by_street,
            by_position_street,
            vpip: std::array::from_fn(|p| share(&|r: &DealRecord| r.vpip[p])),
            pfr: std::array::from_fn(|p| share(&|r: &DealRecord| r.pfr[p])),
            fallbacks: records.iter().map(|r| r.fallbacks as u64).sum(),
        }
    }
}

/// The flaw a [`Skewed`] bot plays with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// Calls some of the time it would fold.
    Loose,
    /// Folds some of the time it would call or raise facing a bet.
    Tight,
    /// Bets or raises pot some of the time it would check or call.
    Aggressive,
    /// Checks or calls some of the time it would bet or raise.
    Passive,
}

impl Style {
    pub const ALL: [Style; 4] = [
        Style::Loose,
        Style::Tight,
        Style::Aggressive,
        Style::Passive,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Style::Loose => "loose",
            Style::Tight => "tight",
            Style::Aggressive => "aggro",
            Style::Passive => "passive",
        }
    }
}

/// How far a [`Skewed`] bot leans: at each decision, this share of the
/// probability of the actions it gives up moves to the flawed one (as
/// `sixmax_match`'s skewed preflop strategies, but on every street).
pub const SKEW: f64 = 0.15;

/// A pot-size bet or raise, or the most the rules allow if less (at no
/// limit, a pot-size one, not an all-in).
pub fn pot_raise(obs: &Observation, fraction: f64) -> Option<Action> {
    let me = &obs.seats[obs.seat];
    let to_call = obs.current_bet.saturating_sub(me.street_bet);
    let to = obs.current_bet + (fraction * (obs.pot + to_call) as f64).round() as u64;
    match (obs.legal.raise, obs.legal.bet) {
        (Some(r), _) => Some(Action::Raise(to.clamp(r.min_to, r.max_to))),
        (None, Some(b)) => Some(Action::Bet(to.clamp(b.min_to, b.max_to))),
        _ => None,
    }
}

/// Check if free, else call.
fn check_or_call(legal: &LegalActions) -> Action {
    if legal.can_check {
        Action::Check
    } else {
        Action::Call
    }
}

/// A bot played with a flaw: [`SKEW`] of the time it changes the inner
/// bot's action the [`Style`]'s way, where the rules allow it.
pub struct Skewed {
    inner: Box<dyn Bot>,
    style: Style,
    rng: Rng,
}

impl Skewed {
    pub fn new(inner: Box<dyn Bot>, style: Style, seed: u64) -> Self {
        Self {
            inner,
            style,
            rng: Rng::new(mix(seed ^ 0x5ce7)),
        }
    }

    /// `make`'s bot with the flaw.
    pub fn make(make: Make, style: Style) -> Make {
        Arc::new(move |s| Box::new(Skewed::new(make(s), style, s)) as Box<dyn Bot>)
    }
}

impl Bot for Skewed {
    fn act(&mut self, obs: &Observation) -> Option<Action> {
        let a = self
            .inner
            .act(obs)
            .unwrap_or_else(|| fallback_action(&obs.legal));
        let legal = &obs.legal;
        let flip = self.rng.next_f64() < SKEW;
        if !flip {
            return Some(a);
        }
        let aggressive = matches!(a, Action::Bet(_) | Action::Raise(_) | Action::AllIn);
        Some(match self.style {
            Style::Loose if a == Action::Fold && legal.call.is_some() => Action::Call,
            Style::Tight if a != Action::Fold && legal.can_fold => Action::Fold,
            Style::Aggressive if matches!(a, Action::Check | Action::Call) => {
                pot_raise(obs, 1.0).unwrap_or(a)
            }
            Style::Passive if aggressive => check_or_call(legal),
            _ => a,
        })
    }

    fn hand_over(&mut self, summary: &ducy_play::HandSummary) {
        self.inner.hand_over(summary);
    }
}

/// The game's actions in `hand`'s events, in order, to replay them on
/// another deal.
pub fn actions_of(events: &[Event]) -> Vec<Action> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Fold { .. } => Some(Action::Fold),
            Event::Check { .. } => Some(Action::Check),
            Event::Call { .. } => Some(Action::Call),
            Event::Bet { to, .. } => Some(Action::Bet(*to)),
            Event::Raise { to, .. } => Some(Action::Raise(*to)),
            _ => None,
        })
        .collect()
}

/// What kind of action it is, for telling whether a sampled opponent hand
/// would have played the way the real one did: fold, check or call, a bet
/// or raise up to 60% of the pot, a bigger one.
pub fn kind(a: Action, obs: &Observation) -> u8 {
    match a {
        Action::Fold => 0,
        Action::Check | Action::Call => 1,
        Action::AllIn => 3,
        Action::Bet(to) | Action::Raise(to) => {
            let me = &obs.seats[obs.seat];
            let to_call = obs.current_bet.saturating_sub(me.street_bet);
            let frac =
                to.saturating_sub(obs.current_bet) as f64 / (obs.pot + to_call).max(1) as f64;
            if frac <= 0.6 { 2 } else { 3 }
        }
    }
}

/// The multiway best-response probe's settings.
#[derive(Clone, Copy, Debug)]
pub struct ProbeConfig {
    /// The streets the probe picks its own actions on (preflop, flop, turn,
    /// river); at the others it plays the bot.
    pub streets: [bool; 4],
    /// Hands sampled for each opponent still in, weighted by how well the
    /// bot's play with them matches what the opponent did.
    pub particles: usize,
    /// Rollouts per action in each of the two halves: the first half picks
    /// the best action, the second measures it against the bot's own, so
    /// the gain isn't inflated by picking the luckiest estimate.
    pub rollouts: usize,
    /// Weight for an opponent hand whose sampled action didn't match (a
    /// sampled bot can mix, so a mismatch is evidence, not proof).
    pub mismatch: f64,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            streets: [false, true, false, true],
            particles: 24,
            rollouts: 8,
            mismatch: 0.1,
        }
    }
}

/// One probed decision.
#[derive(Clone, Copy, Debug)]
pub struct ProbeDecision {
    pub street: usize,
    /// Chips gained over the bot's own action, measured on the second half
    /// of the rollouts (0 when the probe kept the bot's action).
    pub gain: f64,
    /// Whether the probe played something other than the bot's choice.
    pub changed: bool,
}

/// One probed hand.
#[derive(Clone, Debug)]
pub struct ProbeHand {
    /// The probe's position (index into [`POSITIONS`]).
    pub position: usize,
    /// Chips the probe won in the hand.
    pub probe: i64,
    /// Chips the bot won at that seat on the same deal, same seeds.
    pub bot: i64,
    pub decisions: Vec<ProbeDecision>,
}

/// Every seat's observations and the actions taken, as the hand went.
struct Log {
    seen: Vec<(Observation, Action)>,
}

/// Plays one hand with `bots`, the probe at `probe` (if any) choosing its
/// own actions on the configured streets. Returns the probe seat's chips
/// and its decisions.
#[allow(clippy::too_many_arguments)]
fn play_probed(
    make: &Make,
    table: Table,
    deal: &Deal,
    button: usize,
    seat: usize,
    seeds: &[u64; SEATS],
    probe: Option<(&ProbeConfig, u64)>,
) -> (i64, Vec<ProbeDecision>) {
    let mut bots: Vec<Box<dyn Bot>> = seeds.iter().map(|&s| make(s)).collect();
    let mut hand =
        Hand::new(table.rules, &[table.stack; SEATS], button, deal.clone()).expect("hand");
    let mut log = Log { seen: Vec::new() };
    let mut decisions = Vec::new();
    let mut k = 0u64;
    while let Some(to_act) = hand.to_act() {
        let obs = hand.observation(to_act).expect("to act");
        let bot_action = bots[to_act]
            .act(&obs)
            .unwrap_or_else(|| fallback_action(&obs.legal));
        let mut action = bot_action;
        if let Some((config, pseed)) = probe {
            if to_act == seat && config.streets[street_index(obs.street)] {
                k += 1;
                let (best, d) = best_response(
                    make,
                    table,
                    &hand,
                    &obs,
                    &log,
                    bot_action,
                    config,
                    mix(pseed ^ k),
                );
                action = best;
                decisions.push(d);
            }
        }
        if hand.act(action).is_err() {
            action = fallback_action(&obs.legal);
            hand.act(action).expect("fallback");
        }
        log.seen.push((obs, action));
    }
    let net = hand.result().expect("done").net[seat];
    (net, decisions)
}

/// The probe's choice at `obs`: every action of a short menu (fold, check
/// or call, half pot, pot, and the bot's own choice) tried by rollouts
/// against opponent hands sampled to fit their play.
#[allow(clippy::too_many_arguments)]
fn best_response(
    make: &Make,
    table: Table,
    hand: &Hand,
    obs: &Observation,
    log: &Log,
    bot_action: Action,
    config: &ProbeConfig,
    seed: u64,
) -> (Action, ProbeDecision) {
    let street = street_index(obs.street);
    let me = obs.seat;
    let legal = &obs.legal;
    // The menu, the bot's own action first.
    let mut menu = vec![bot_action];
    let mut add = |a: Option<Action>| {
        if let Some(a) = a {
            if !menu.contains(&a) {
                menu.push(a);
            }
        }
    };
    add(legal.can_fold.then_some(Action::Fold));
    add(Some(check_or_call(legal)));
    add(pot_raise(obs, 0.5));
    add(pot_raise(obs, 1.0));
    let mut rng = Rng::new(seed);
    let known: Deck = {
        let mut d = obs.hole_cards;
        for &c in &obs.board {
            d |= c;
        }
        d
    };
    let unseen: Vec<Card> = Deck::all_cards()
        .iter(false)
        .filter(|c| !known.has_card(c))
        .collect();
    let k = obs.rules.variant.hole_cards();
    let live: Vec<usize> = (0..SEATS)
        .filter(|&s| s != me && !obs.seats[s].folded)
        .collect();
    // Each live opponent's sampled hands and their weights.
    let mut particles: Vec<Vec<(Vec<Card>, f64)>> = Vec::with_capacity(live.len());
    for &opp in &live {
        let mine: Vec<&(Observation, Action)> =
            log.seen.iter().filter(|(o, _)| o.seat == opp).collect();
        let mut ps = Vec::with_capacity(config.particles);
        for p in 0..config.particles {
            let cards = sample_cards(&unseen, k, 0, &mut rng);
            let mut w = 1.0;
            for (i, (o, did)) in mine.iter().enumerate() {
                let mut view = o.clone();
                view.hole_cards = cards.iter().fold(Deck::empty(), |mut d, &c| {
                    d |= c;
                    d
                });
                let mut bot = make(mix(seed ^ (p as u64) << 20 ^ (opp as u64) << 8 ^ i as u64));
                let a = bot
                    .act(&view)
                    .unwrap_or_else(|| fallback_action(&view.legal));
                if kind(a, &view) != kind(*did, o) {
                    w *= config.mismatch;
                }
            }
            ps.push((cards, w));
        }
        particles.push(ps);
    }
    let history = actions_of(hand.events());
    let board = obs.board.clone();
    let n = config.rollouts.max(1);
    // [half][action] sums of the probe's chips.
    let mut sums = vec![[0.0f64; 2]; menu.len()];
    let mut counts = vec![[0u32; 2]; menu.len()];
    for r in 0..2 * n {
        let half = r / n;
        let rseed = mix(seed ^ 0xabcd ^ r as u64);
        let mut rr = Rng::new(rseed);
        let Some(deal) = rollout_deal(obs, &live, &particles, &unseen, &board, k, &mut rr) else {
            continue;
        };
        let mut start =
            Hand::new(table.rules, &[table.stack; SEATS], obs.button, deal).expect("hand");
        if history.iter().any(|&a| start.act(a).is_err()) || start.to_act() != Some(me) {
            continue;
        }
        let seeds: [u64; SEATS] = std::array::from_fn(|s| mix(rseed ^ s as u64 ^ 0x77));
        for (i, &a) in menu.iter().enumerate() {
            let mut h = start.clone();
            if h.act(a).is_err() {
                continue;
            }
            let net = finish(make, &mut h, &seeds);
            sums[i][half] += net[me] as f64;
            counts[i][half] += 1;
        }
    }
    let q = |i: usize, half: usize| {
        if counts[i][half] == 0 {
            f64::NEG_INFINITY
        } else {
            sums[i][half] / counts[i][half] as f64
        }
    };
    let best = (0..menu.len())
        .max_by(|&a, &b| {
            q(a, 0)
                .partial_cmp(&q(b, 0))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(0);
    // Keep the bot's action unless another one looked better (ties keep it).
    let best = if q(best, 0) > q(0, 0) { best } else { 0 };
    let gain = if best == 0 || !q(best, 1).is_finite() || !q(0, 1).is_finite() {
        0.0
    } else {
        q(best, 1) - q(0, 1)
    };
    (
        menu[best],
        ProbeDecision {
            street,
            gain,
            changed: best != 0,
        },
    )
}

/// `k` cards from `pool` not in `used` (a bit per index of `pool`).
fn sample_cards(pool: &[Card], k: usize, used: u64, rng: &mut Rng) -> Vec<Card> {
    let mut taken = used;
    let mut out = Vec::with_capacity(k);
    while out.len() < k {
        let i = (rng.next_u64() % pool.len() as u64) as usize;
        if taken & 1 << i == 0 {
            taken |= 1 << i;
            out.push(pool[i]);
        }
    }
    out
}

/// A deal for a rollout: the probe's cards and the board so far as they
/// are, each live opponent a hand drawn from its weighted samples (cards
/// not clashing), the folded seats and the rest of the board at random.
fn rollout_deal(
    obs: &Observation,
    live: &[usize],
    particles: &[Vec<(Vec<Card>, f64)>],
    unseen: &[Card],
    board: &[Card],
    k: usize,
    rng: &mut Rng,
) -> Option<Deal> {
    let index = |c: &Card| unseen.iter().position(|u| u == c).expect("unseen");
    {
        let mut used = 0u64;
        let mut holes: Vec<Option<Vec<Card>>> = vec![None; SEATS];
        // Opponents in a random order, each drawing from its samples that
        // don't clash with the cards already given (at random if all do).
        let mut order: Vec<usize> = (0..live.len()).collect();
        for i in (1..order.len()).rev() {
            order.swap(i, (rng.next_u64() % (i as u64 + 1)) as usize);
        }
        for j in order {
            let ps: Vec<(u64, f64, &Vec<Card>)> = particles[j]
                .iter()
                .map(|(c, w)| (c.iter().fold(0u64, |m, x| m | 1 << index(x)), *w, c))
                .filter(|(bits, _, _)| used & bits == 0)
                .collect();
            let total: f64 = ps.iter().map(|p| p.1).sum();
            let cards = if ps.is_empty() || total <= 0.0 {
                sample_cards(unseen, k, used, rng)
            } else {
                let mut x = rng.next_f64() * total;
                let mut pick = ps.len() - 1;
                for (i, p) in ps.iter().enumerate() {
                    if x < p.1 {
                        pick = i;
                        break;
                    }
                    x -= p.1;
                }
                ps[pick].2.clone()
            };
            used |= cards.iter().fold(0u64, |m, x| m | 1 << index(x));
            holes[live[j]] = Some(cards);
        }
        let mut hole_decks = Vec::with_capacity(SEATS);
        for (seat, h) in holes.iter().enumerate() {
            let cards = if seat == obs.seat {
                obs.hole_cards.iter(false).collect()
            } else if let Some(h) = h {
                h.clone()
            } else {
                let c = sample_cards(unseen, k, used, rng);
                used |= c.iter().fold(0u64, |m, x| m | 1 << index(x));
                c
            };
            hole_decks.push(cards.iter().fold(Deck::empty(), |mut d, &c| {
                d |= c;
                d
            }));
        }
        let rest = sample_cards(unseen, 5 - board.len(), used, rng);
        let full: Vec<Card> = board.iter().copied().chain(rest).collect();
        let full: [Card; 5] = full.try_into().ok()?;
        Deal::new(obs.rules.variant, hole_decks, full).ok()
    }
}

/// Plays `hand` to the end with fresh bots; every seat's chips.
fn finish(make: &Make, hand: &mut Hand, seeds: &[u64; SEATS]) -> Vec<i64> {
    let mut bots: Vec<Box<dyn Bot>> = seeds.iter().map(|&s| make(s)).collect();
    while let Some(s) = hand.to_act() {
        let obs = hand.observation(s).expect("to act");
        let a = bots[s]
            .act(&obs)
            .unwrap_or_else(|| fallback_action(&obs.legal));
        if hand.act(a).is_err() {
            hand.act(fallback_action(&obs.legal)).expect("fallback");
        }
    }
    hand.result().expect("done").net.clone()
}

/// The multiway local best response (#370): `hands` hands of six copies of
/// the bot, one seat (each position in turn) a probe that picks its own
/// action on `config.streets`, the others the bot. Each hand is also played
/// without the probe (same deal, same seeds), so its result can be set
/// against the bot's on the same cards.
///
/// What makes it cheap, and what that costs:
/// - The probe picks only on the configured streets (the report card uses
///   the flop and the river) and only from a short menu: fold, check or
///   call, half-pot and pot bets or raises, and the bot's own choice. A
///   best response with every size on every street would find more, so
///   this is a lower bound on the leak.
/// - Opponents' hands: `config.particles` random hands per opponent still
///   in, weighted by whether the bot, holding each, would have taken the
///   same kind of action at each of the opponent's decisions (one sampled
///   action per decision: fold / check-call / small raise / big raise). The
///   sampled hands are a rough range, so the rollouts see opponents a bit
///   wider than they are.
/// - After its choice the probe plays the bot in the rollouts: each gain is
///   one decision changed, as in LBR.
/// - The gain is measured on rollouts apart from those that chose the
///   action (common random numbers across actions), so picking the max of
///   noisy estimates doesn't show as a gain; with few rollouts a real gain
///   is missed more often than a false one is counted.
/// - But the estimate is only as good as the sampled ranges: on the
///   existing PLO6 bots (#370) it estimated +50 to +65 bb/100 while the
///   probe's played result on the same deals was about 0 (mw-plo6) or
///   below 0 (plo6). So [`ProbeSummary::played`] is the check on
///   [`ProbeSummary::gain`], and a gain it doesn't confirm isn't a leak.
pub fn probe(
    make: &Make,
    table: Table,
    hands: u64,
    seed: u64,
    threads: usize,
    config: ProbeConfig,
) -> Vec<ProbeHand> {
    let threads = threads.max(1) as u64;
    let chunks: Vec<Vec<ProbeHand>> = thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                scope.spawn(move || {
                    (t..hands)
                        .step_by(threads as usize)
                        .map(|h| probe_hand(make, table, h, seed, &config))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("thread"))
            .collect()
    });
    let mut rows: Vec<Option<ProbeHand>> = vec![None; hands as usize];
    for (t, chunk) in chunks.into_iter().enumerate() {
        for (i, r) in chunk.into_iter().enumerate() {
            rows[t + i * threads as usize] = Some(r);
        }
    }
    rows.into_iter().map(|r| r.expect("every hand")).collect()
}

/// Probed hand `h`: position `h % 6`, the button moving every six hands.
pub fn probe_hand(make: &Make, table: Table, h: u64, seed: u64, config: &ProbeConfig) -> ProbeHand {
    let deal = Deal::random(table.rules.variant, SEATS, Some(mix(seed ^ h))).expect("deal");
    let position = (h % SEATS as u64) as usize;
    let button = ((h / SEATS as u64) % SEATS as u64) as usize;
    let seat = (button + position) % SEATS;
    let seeds: [u64; SEATS] = std::array::from_fn(|s| mix(seed ^ (h << 8) ^ s as u64));
    let (bot, _) = play_probed(make, table, &deal, button, seat, &seeds, None);
    let (probe, decisions) = play_probed(
        make,
        table,
        &deal,
        button,
        seat,
        &seeds,
        Some((config, mix(seed ^ h ^ 0x9e))),
    );
    ProbeHand {
        position,
        probe,
        bot,
        decisions,
    }
}

/// A probe run's numbers, in bb/100 hands of the probe seat.
#[derive(Clone, Debug)]
pub struct ProbeSummary {
    pub hands: usize,
    /// The leak: the probe's measured gains over the bot's own choices, per
    /// 100 hands.
    pub gain: Rate,
    /// By street: gains at that street's decisions, per 100 hands.
    pub gain_by_street: [Rate; 4],
    /// By position: per 100 hands at that position.
    pub gain_by_position: [Rate; SEATS],
    /// Probed decisions by street, and the share where the probe changed
    /// the bot's action.
    pub decisions: [usize; 4],
    pub changed: [f64; 4],
    /// The probe's played result minus the bot's on the same deals (noisier,
    /// but with nothing estimated).
    pub played: Rate,
}

impl ProbeSummary {
    pub fn of(hands: &[ProbeHand], big_blind: u64) -> Self {
        let per = 100.0 / big_blind as f64;
        let gain_of = |h: &ProbeHand, street: Option<usize>| {
            h.decisions
                .iter()
                .filter(|d| street.is_none_or(|s| d.street == s))
                .map(|d| d.gain)
                .sum::<f64>()
        };
        let gain = Rate::of(hands.iter().map(|h| gain_of(h, None)), per);
        let gain_by_street =
            std::array::from_fn(|s| Rate::of(hands.iter().map(|h| gain_of(h, Some(s))), per));
        let gain_by_position = std::array::from_fn(|p| {
            Rate::of(
                hands
                    .iter()
                    .filter(|h| h.position == p)
                    .map(|h| gain_of(h, None)),
                per,
            )
        });
        let decisions = std::array::from_fn(|s| {
            hands
                .iter()
                .flat_map(|h| &h.decisions)
                .filter(|d| d.street == s)
                .count()
        });
        let changed = std::array::from_fn(|s| {
            let n = decisions[s].max(1) as f64;
            100.0
                * hands
                    .iter()
                    .flat_map(|h| &h.decisions)
                    .filter(|d| d.street == s && d.changed)
                    .count() as f64
                / n
        });
        let played = Rate::of(hands.iter().map(|h| (h.probe - h.bot) as f64), per);
        Self {
            hands: hands.len(),
            gain,
            gain_by_street,
            gain_by_position,
            decisions,
            changed,
            played,
        }
    }
}
