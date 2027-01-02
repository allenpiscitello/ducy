//! Solves one river spot family with the real river solver and reports, as
//! mixed-strategy percentages, how the button bets and how the big blind
//! answers each size:
//!
//!     cargo run --release -p ducy-gto --example plo_river_spot -- \
//!         --cards cards.bin --blueprint blueprint.bin
//!
//! The spot: an unpaired board with exactly three cards of one suit; the
//! big blind (out of position) checks the river and the button bets. Boards
//! are drawn at random, half with the flush completing on the river. For
//! each board and each line to the river (`--lines`, default `xx,hh`: `xx`
//! is a pot-raised pot checked through on flop and turn, `hh` the button
//! betting half the pot on flop and turn and getting called), both ranges
//! are sampled from the blueprint (`sample_range`, weighted by how likely
//! the blueprint was to play the line with the hand), and the river is
//! solved with Discounted CFR, both players on `--menu` (default bets 0.1,
//! 0.25, 0.33, 0.5, 0.75 and the pot, raises half and the pot, then the
//! pot). No gadget: this is the subgame's own equilibrium for those ranges.
//!
//! Options: `--boards N` (default 24), `--hands N` per range (512),
//! `--iterations N` (400), `--threads N` (8), `--seed N`.

use std::{collections::BTreeMap, sync::Mutex};

use ducy_gto::{
    Rng,
    holdem::{
        blueprint::Blueprint,
        cards::{Card, bit, card, mask, rank, suit, to_string},
        hunl::{Betting, Hunl, HunlAction, HunlConfig, Size},
    },
    omaha::{
        abstraction::{BoardView, PloAbstraction},
        river::{
            PloRiverSolver, RiverRange, best_response_value, parse_menu, reach_weight, sample_range,
        },
        showdown::draw,
    },
};

fn arg(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn num(name: &str, default: usize) -> usize {
    arg(name).map_or(default, |v| v.replace('_', "").parse().expect(name))
}

/// Hand classes for the river, given the flush suit.
const CLASSES: [&str; 10] = [
    "straight flush",
    "nut flush",
    "2nd-nut flush",
    "3rd/4th-nut flush",
    "low flush",
    "straight + top suit card",
    "straight",
    "set/2 pair + top suit card",
    "set/2 pair",
    "worse",
];

/// Blockers: holds the highest or second highest card of the flush suit
/// not on the board (the A and K unless one is on the board).
const BLOCKERS: [&str; 3] = ["neither", "2nd suit card (K)", "top suit card (A)"];

/// A hand plays one action "purely" at this probability or more.
const PURE: f64 = 0.95;

/// 5-card category: 8 straight flush, 5 flush, 4 straight, 3 trips, 2 two
/// pair, 1 pair, 0 high card (the board is unpaired, so no full house or
/// quads).
fn category(five: [Card; 5]) -> u8 {
    let flush = five.iter().all(|&c| suit(c) == suit(five[0]));
    let mut ranks: Vec<u8> = five.iter().map(|&c| rank(c)).collect();
    ranks.sort_unstable();
    let mut counts = [0u8; 13];
    for &r in &ranks {
        counts[r as usize] += 1;
    }
    let distinct = counts.iter().filter(|&&c| c > 0).count();
    let straight = distinct == 5 && (ranks[4] - ranks[0] == 4 || ranks == [0, 1, 2, 3, 12]);
    let max = *counts.iter().max().unwrap();
    let pairs = counts.iter().filter(|&&c| c == 2).count();
    if straight && flush {
        8
    } else if flush {
        5
    } else if straight {
        4
    } else if max == 3 {
        3
    } else if pairs == 2 {
        2
    } else if pairs == 1 {
        1
    } else {
        0
    }
}

/// The hand's class index and blocker index.
fn classify(hole: &[Card], board: &[Card; 5], fs: u8) -> (usize, usize) {
    let bm = mask(board);
    // Flush-suit ranks not on the board, best first.
    let free: Vec<u8> = (0..13u8)
        .rev()
        .filter(|&r| bm & bit(card(r, fs)) == 0)
        .collect();
    let blocker = if hole.contains(&card(free[0], fs)) {
        2
    } else if hole.contains(&card(free[1], fs)) {
        1
    } else {
        0
    };
    let mut best = 0u8;
    let mut flush_top: Option<usize> = None;
    for i in 0..hole.len() {
        for j in i + 1..hole.len() {
            for a in 0..5 {
                for b in a + 1..5 {
                    for c in b + 1..5 {
                        let five = [hole[i], hole[j], board[a], board[b], board[c]];
                        let cat = category(five);
                        best = best.max(cat);
                        if cat == 5 {
                            let top = rank(hole[i]).max(rank(hole[j]));
                            let pos = free.iter().position(|&r| r == top).unwrap();
                            flush_top = Some(flush_top.map_or(pos, |p| p.min(pos)));
                        }
                    }
                }
            }
        }
    }
    let class = match best {
        8 => 0,
        5 => match flush_top.unwrap() {
            0 => 1,
            1 => 2,
            2 | 3 => 3,
            _ => 4,
        },
        4 if blocker == 2 => 5,
        4 => 6,
        2 | 3 if blocker == 2 => 7,
        2 | 3 => 8,
        _ => 9,
    };
    (class, blocker)
}

/// A random unpaired board with exactly three cards of one suit. Not
/// `monotone`: the flush completes on the river when `variant`. `monotone`:
/// the flop is the three suited cards, and when `variant` the turn and river
/// add a straight possibility the flop didn't have (a 5-rank window with
/// three board cards), otherwise they don't.
fn board(rng: &mut Rng, variant: bool, monotone: bool) -> ([Card; 5], u8) {
    loop {
        if monotone {
            let mut used = 0u64;
            let b: Vec<Card> = (0..5).map(|_| draw(&mut used, rng)).collect();
            let b: [Card; 5] = b.try_into().unwrap();
            let fs = suit(b[0]);
            let mut ranks: Vec<u8> = b.iter().map(|&c| rank(c)).collect();
            ranks.sort_unstable();
            ranks.dedup();
            if ranks.len() < 5
                || suit(b[1]) != fs
                || suit(b[2]) != fs
                || suit(b[3]) == fs
                || suit(b[4]) == fs
            {
                continue;
            }
            let flop = windows(&b[..3]);
            if (windows(&b) > flop) == variant {
                return (b, fs);
            }
            continue;
        }
        let mut used = 0u64;
        let b: Vec<Card> = (0..5).map(|_| draw(&mut used, rng)).collect();
        let b: [Card; 5] = b.try_into().unwrap();
        let mut ranks: Vec<u8> = b.iter().map(|&c| rank(c)).collect();
        ranks.sort_unstable();
        ranks.dedup();
        if ranks.len() < 5 {
            continue;
        }
        let mut per = [0; 4];
        for &c in &b {
            per[suit(c) as usize] += 1;
        }
        let Some(fs) = (0..4u8).find(|&s| per[s as usize] == 3) else {
            continue;
        };
        if (suit(b[4]) == fs) == variant {
            return (b, fs);
        }
    }
}

/// How many 5-rank windows hold three or more of `cards`' ranks.
fn windows(cards: &[Card]) -> usize {
    let mut has = [false; 14];
    for &c in cards {
        has[rank(c) as usize + 1] = true;
        if rank(c) == 12 {
            has[0] = true;
        }
    }
    (0..=9)
        .filter(|&lo| (lo..lo + 5).filter(|&r| has[r]).count() >= 3)
        .count()
}

/// How many 5-rank windows (wheel included) hold three or more board ranks,
/// and whether one holds four (a one-card straight).
fn straightness(board: &[Card; 5]) -> (usize, bool) {
    let mut has = [false; 14];
    for &c in board {
        has[rank(c) as usize + 1] = true;
        if rank(c) == 12 {
            has[0] = true;
        }
    }
    let mut windows = 0;
    let mut four = false;
    for lo in 0..=9 {
        let n = (lo..lo + 5).filter(|&r| has[r]).count();
        windows += usize::from(n >= 3);
        four |= n >= 4;
    }
    (windows, four)
}

/// Weighted sums: total weight, and weight per action (keys starting `#`
/// count hands that play one action purely, or mix).
#[derive(Default, Clone)]
struct Tally {
    weight: f64,
    actions: BTreeMap<String, f64>,
}

impl Tally {
    fn add(&mut self, w: f64, probs: &[(String, f64)]) {
        self.weight += w;
        for (a, p) in probs {
            *self.actions.entry(a.clone()).or_default() += w * p;
        }
    }

    fn merge(&mut self, o: Tally) {
        self.weight += o.weight;
        for (a, x) in o.actions {
            *self.actions.entry(a).or_default() += x;
        }
    }

    fn pct(&self, a: &str) -> f64 {
        self.actions.get(a).copied().unwrap_or(0.0) / self.weight.max(1e-12) * 100.0
    }

    fn raise(&self) -> f64 {
        self.actions
            .iter()
            .filter(|(a, _)| a.starts_with("raise"))
            .map(|(_, v)| v)
            .sum::<f64>()
            / self.weight.max(1e-12)
            * 100.0
    }
}

type Tallies = BTreeMap<String, Tally>;

fn add(t: &mut Tallies, key: String, w: f64, probs: &[(String, f64)]) {
    t.entry(key).or_default().add(w, probs);
}

/// Probabilities merged by label, plus a `#pure <action>` or `#mixed` mark.
fn with_purity(probs: Vec<(String, f64)>) -> Vec<(String, f64)> {
    let mut merged: BTreeMap<String, f64> = BTreeMap::new();
    for (a, p) in probs {
        *merged.entry(a).or_default() += p;
    }
    let (top, p) = merged
        .iter()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(a, p)| (a.clone(), *p))
        .unwrap();
    let mark = if p >= PURE {
        // Bets of any size count as one action for purity.
        let kind = top.split(' ').next().unwrap().to_string();
        format!("#pure {kind}")
    } else {
        let bets: f64 = merged
            .iter()
            .filter(|(a, _)| a.starts_with("bet") || a.starts_with("raise"))
            .map(|(_, p)| p)
            .sum();
        let passive = 1.0 - bets;
        if passive >= PURE || bets >= PURE {
            // One action kind, several sizes.
            if bets >= PURE {
                "#pure aggression, mixed sizes".into()
            } else {
                "#mixed".into()
            }
        } else {
            "#mixed".into()
        }
    };
    let mut out: Vec<(String, f64)> = merged.into_iter().collect();
    out.push((mark, 1.0));
    out
}

fn mix_text(probs: &[(String, f64)]) -> String {
    probs
        .iter()
        .filter(|(a, p)| !a.starts_with('#') && *p >= 0.005)
        .map(|(a, p)| format!("{a} {:.0}%", p * 100.0))
        .collect::<Vec<_>>()
        .join(", ")
}

fn hand_text(h: &[Card]) -> String {
    let mut h = h.to_vec();
    h.sort_by(|a, b| b.cmp(a));
    h.iter().map(|&c| to_string(c)).collect()
}

fn bet_label(to: u64, b: &Betting) -> String {
    let f = b.pot_fraction(to);
    let kind = if b.current_bet == 0 { "bet" } else { "raise" };
    if to >= b.all_in_to() {
        format!("{kind} {f:.2} (all-in)")
    } else {
        format!("{kind} {f:.2}")
    }
}

/// The chips a menu size `f` bets at `b`, as the tree works it out: the pot
/// fraction, rounded, clamped to the legal minimum and maximum.
fn menu_to(b: &Betting, f: f64) -> u64 {
    let max = b.max_to(true);
    let to = b.current_bet + (f * (b.pot() + b.to_call()) as f64).round() as u64;
    to.clamp(b.min_to().min(max), max)
}

/// A first bet labelled by the smallest menu size that comes out at `to`
/// (so a tenth of the pot clamped up to the minimum bet is still "0.10").
fn nominal_bet(b: &Betting, fracs: &[f64], to: u64) -> String {
    match fracs.iter().find(|&&f| menu_to(b, f) == to) {
        Some(f) => format!("bet {f:.2}"),
        None => bet_label(to, b),
    }
}

fn label(a: &HunlAction, b: &Betting) -> String {
    match *a {
        HunlAction::Fold => "fold".into(),
        HunlAction::Check => "check".into(),
        HunlAction::Call => "call".into(),
        HunlAction::Bet(to) | HunlAction::Raise(to) => bet_label(to, b),
    }
}

/// Raises go into two bands: about half the pot, and about the pot.
fn band(l: String) -> String {
    match l.strip_prefix("raise ") {
        Some(f) => {
            let f: f64 = f.split(' ').next().unwrap().parse().unwrap();
            if f < 0.75 {
                "raise 0.5".into()
            } else {
                "raise pot".into()
            }
        }
        None => l,
    }
}

/// A line's steps on the blueprint tree: button pot-raises, big blind
/// calls, then on flop and turn either check-check (`xx`) or check, button
/// bets half the pot (`hh`) or the pot (`pp`), call.
fn line_steps(tree: &ducy_gto::holdem::hunl::BettingTree, line: &str) -> (Vec<(u32, usize)>, u32) {
    let mut node = 0u32;
    let mut steps = Vec::new();
    let mut take = |pick: &dyn Fn(&HunlAction, &Betting) -> bool| {
        let n = &tree.nodes[node as usize];
        let i = n
            .actions
            .iter()
            .position(|a| pick(a, &n.betting))
            .unwrap_or_else(|| panic!("no such action at node {node}: {:?}", n.actions));
        steps.push((node, i));
        node = n.children[i];
    };
    take(&|a, _| matches!(a, HunlAction::Raise(_)));
    take(&|a, _| *a == HunlAction::Call);
    for _street in 0..2 {
        match line {
            "xx" => {
                take(&|a, _| *a == HunlAction::Check);
                take(&|a, _| *a == HunlAction::Check);
            }
            "hh" => {
                take(&|a, _| *a == HunlAction::Check);
                take(&|a, b| match a {
                    HunlAction::Bet(to) => (b.pot_fraction(*to) - 0.5).abs() < 0.05,
                    _ => false,
                });
                take(&|a, _| *a == HunlAction::Call);
            }
            "pp" => {
                take(&|a, _| *a == HunlAction::Check);
                take(&|a, b| match a {
                    HunlAction::Bet(to) => (b.pot_fraction(*to) - 1.0).abs() < 0.05,
                    _ => false,
                });
                take(&|a, _| *a == HunlAction::Call);
            }
            l => panic!("unknown line {l}"),
        }
    }
    assert_eq!(tree.nodes[node as usize].betting.street, 3);
    (steps, node)
}

struct Out {
    bets: Tallies,
    responses: Tallies,
    /// Example hands by key: (is mixed, text).
    examples: BTreeMap<String, Vec<(bool, String)>>,
    per_board: Vec<String>,
    expl: Vec<f64>,
}

fn main() {
    let cards = PloAbstraction::load(&std::fs::read(arg("--cards").expect("--cards")).unwrap())
        .expect("a PLO abstraction");
    assert_eq!(cards.config.hole_cards, 6, "written for PLO6");
    let config = HunlConfig::pot_limit_omaha_lean(num("--bb", 100) as u64);
    let game = Hunl::<_, 6>::with_cards(config.clone(), Some(&cards));
    let bytes = std::fs::read(arg("--blueprint").expect("--blueprint")).unwrap();
    let blueprint = Blueprint::load(&bytes, &game, &cards).expect("a blueprint for this game");
    let tree = &game.tree;
    let boards = num("--boards", 24);
    let hands = num("--hands", 512);
    let iterations = num("--iterations", 400);
    let threads = num("--threads", 8);
    let seed = num("--seed", 381) as u64;
    let menu_text = arg("--menu").unwrap_or_else(|| "0.1,0.25,0.33,0.5,0.75,1/0.5,1/1".into());
    let mut solve_config = config.clone();
    solve_config.menu.postflop = parse_menu(&menu_text).expect("--menu");
    // `--kind monotone`: the flop is three of a suit and the turn and river
    // are clean (see `board`); otherwise three of a suit by the river.
    let monotone = arg("--kind").is_some_and(|k| k == "monotone");
    let lines: Vec<String> = arg("--lines")
        .unwrap_or_else(|| {
            if monotone {
                "pp".into()
            } else {
                "xx,hh".into()
            }
        })
        .split(',')
        .map(String::from)
        .collect();

    let mut rng = Rng::new(seed);
    if monotone {
        println!("# River spot: monotone flop, clean turn and river, BB checks, button bets\n");
    } else {
        println!("# River spot: unpaired board, three of a suit, BB checks, button bets\n");
    }
    println!(
        "Model PLO6, {} BB. Solve: {iterations} iterations, {hands} hands per range, menu `{menu_text}` (bets / raises / re-raises, pot fractions) for both players, {boards} boards × {} lines.\n",
        config.stack / config.big_blind,
        lines.len()
    );
    // How often the blueprint plays each line: mean reach over random
    // hands, per player, on random boards of this kind.
    println!("## Lines\n");
    let fracs: Vec<f64> = solve_config.menu.postflop[0]
        .iter()
        .filter_map(|s| match s {
            Size::Pot(f) => Some(*f),
            _ => None,
        })
        .collect();
    println!(
        "| line | river pot | stacks behind | button's bet sizes in chips (after a check) | button reach | big blind reach |"
    );
    println!("|---|---|---|---|---|---|");
    for line in &lines {
        let (steps, node) = line_steps(tree, line);
        let b = &tree.nodes[node as usize].betting;
        let mut reach = [0f64; 2];
        let n = 2000;
        for i in 0..n {
            let (bd, _) = board(&mut rng, i % 2 == 0, monotone);
            let views = [BoardView::new(&bd[..3]), BoardView::new(&bd[..4])];
            for (p, r) in reach.iter_mut().enumerate() {
                let mut used = mask(&bd);
                let h: Vec<Card> = (0..6).map(|_| draw(&mut used, &mut rng)).collect();
                *r += reach_weight(&cards, &blueprint, tree, &steps, p, &h, &views);
            }
        }
        let after_check = b.play(HunlAction::Check);
        let chips: Vec<String> = fracs
            .iter()
            .map(|&f| format!("{f}: {}", menu_to(&after_check, f)))
            .collect();
        println!(
            "| {line} | {} | {} | {} | {:.3} | {:.3} |",
            b.pot(),
            b.stack[0],
            chips.join(", "),
            reach[0] / n as f64,
            reach[1] / n as f64
        );
    }
    println!(
        "\nReach: the blueprint's probability of taking the line's actions with a random hand on such boards. Chips: blinds 1/2, so the river pot in big blinds is half the number shown.\n"
    );

    // Jobs: (board, flush suit, group, seed). A group is a line, and for
    // monotone flops whether the turn and river added a straight.
    let mut jobs = Vec::new();
    let mut groups: Vec<String> = Vec::new();
    for i in 0..boards {
        let (b, fs) = board(&mut rng, i % 2 == 0, monotone);
        for line in &lines {
            let group = match (monotone, i % 2 == 0) {
                (false, _) => line.clone(),
                (true, true) => format!("{line}, straight added"),
                (true, false) => format!("{line}, no new straight"),
            };
            if !groups.contains(&group) {
                groups.push(group.clone());
            }
            jobs.push((b, fs, group, rng.next_u64()));
        }
    }
    let out = Mutex::new(Out {
        bets: Tallies::new(),
        responses: Tallies::new(),
        examples: BTreeMap::new(),
        per_board: Vec::new(),
        expl: Vec::new(),
    });
    let next = Mutex::new(0usize);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let j = {
                        let mut n = next.lock().unwrap();
                        *n += 1;
                        *n - 1
                    };
                    let Some((bd, fs, line, job_seed)) = jobs.get(j).cloned() else {
                        break;
                    };
                    solve_one(
                        &cards,
                        &blueprint,
                        tree,
                        &solve_config,
                        (bd, fs, &line, job_seed),
                        hands,
                        iterations,
                        &out,
                    );
                }
            });
        }
    });
    groups.sort();
    report(out.into_inner().unwrap(), &groups);
}

#[allow(clippy::too_many_arguments)]
fn solve_one(
    cards: &PloAbstraction,
    blueprint: &Blueprint,
    tree: &ducy_gto::holdem::hunl::BettingTree,
    solve_config: &HunlConfig,
    (bd, fs, line, job_seed): ([Card; 5], u8, &str, u64),
    hands: usize,
    iterations: usize,
    out: &Mutex<Out>,
) {
    // `line` is the group: the betting line, then any label after a comma.
    let (steps, node) = line_steps(tree, line.split(',').next().unwrap());
    let root = tree.nodes[node as usize].betting.clone();
    let mut rng = Rng::new(job_seed);
    let mut sample = |p: usize| -> RiverRange {
        sample_range(
            cards, blueprint, tree, &steps, p, &bd, 0, hands, None, &mut rng,
        )
    };
    let ranges = [sample(0), sample(1)];
    let mut solver = PloRiverSolver::new(&bd, &root, solve_config, &[], ranges.clone());
    let clock = std::time::Instant::now();
    solver.run(iterations, None);
    let secs = clock.elapsed().as_secs_f64();
    let avg = solver.average();
    let pot = root.pot() as f64;
    // Exploitability: mean best-response gain of the two players,
    // in-sample, as a share of the river pot.
    let br: f64 = (0..2)
        .map(|p| best_response_value(&solver.tree, &bd, p, &ranges[1 - p], &avg, &ranges[p]))
        .sum::<f64>()
        / 2.0;
    let expl = br / pot * 100.0;
    let t = &solver.tree;
    let check = t.follow(&[HunlAction::Check]).unwrap();
    let ip = &t.nodes[check as usize];
    let (bn, bb) = (&ranges[0], &ranges[1]);
    let (n0, n1) = (bn.hands.len(), bb.hands.len());
    // The big blind's check probability per hand.
    let xi = t.nodes[0]
        .actions
        .iter()
        .position(|a| *a == HunlAction::Check)
        .unwrap();
    let bb_check: Vec<f64> = (0..n1).map(|h| avg[0][xi * n1 + h] as f64).collect();
    let bb_check_freq: f64 = bb_check
        .iter()
        .zip(&bb.weights)
        .map(|(a, w)| a * *w as f64)
        .sum();
    let mut bets = Tallies::new();
    let mut responses = Tallies::new();
    let mut examples: BTreeMap<String, Vec<(bool, String)>> = BTreeMap::new();
    let board_text: String = bd
        .iter()
        .map(|&c| to_string(c))
        .collect::<Vec<_>>()
        .join(" ");
    // The button after the check.
    let ib = &avg[check as usize];
    let fracs: Vec<f64> = solve_config.menu.postflop[0]
        .iter()
        .filter_map(|s| match s {
            Size::Pot(f) => Some(*f),
            _ => None,
        })
        .collect();
    let labels: Vec<String> = ip
        .actions
        .iter()
        .map(|a| match *a {
            HunlAction::Bet(to) => nominal_bet(&ip.betting, &fracs, to),
            _ => label(a, &ip.betting),
        })
        .collect();
    for h in 0..n0 {
        let (class, blk) = classify(&bn.hands[h], &bd, fs);
        let probs = with_purity(
            labels
                .iter()
                .enumerate()
                .map(|(a, l)| (l.clone(), ib[a * n0 + h] as f64))
                .collect(),
        );
        let w = bn.weights[h] as f64;
        add(&mut bets, format!("{line}|all"), w, &probs);
        add(&mut bets, "all|all".into(), w, &probs);
        add(&mut bets, format!("all|{class:02}"), w, &probs);
        add(&mut bets, format!("blk|{class:02}|{blk}"), w, &probs);
        let mixed = probs.iter().any(|(a, _)| a == "#mixed");
        examples
            .entry(format!("bet|{class:02}"))
            .or_default()
            .push((
                mixed,
                format!(
                    "{} on {board_text} ({line}): {}",
                    hand_text(&bn.hands[h]),
                    mix_text(&probs)
                ),
            ));
    }
    // The big blind's answer to each bet.
    for (a, &child) in ip.actions.iter().zip(&ip.children) {
        let HunlAction::Bet(to) = *a else { continue };
        let size = nominal_bet(&ip.betting, &fracs, to);
        let x = &t.nodes[child as usize];
        let s = &avg[child as usize];
        let labels: Vec<String> = x
            .actions
            .iter()
            .map(|a| band(label(a, &x.betting)))
            .collect();
        for h in 0..n1 {
            let (class, blk) = classify(&bb.hands[h], &bd, fs);
            let probs = with_purity(
                labels
                    .iter()
                    .enumerate()
                    .map(|(ai, l)| (l.clone(), s[ai * n1 + h] as f64))
                    .collect(),
            );
            // Weight: the hand's share of the checking range.
            let w = bb.weights[h] as f64 * bb_check[h];
            if w <= 0.0 {
                continue;
            }
            add(&mut responses, format!("{size}|all|all"), w, &probs);
            add(&mut responses, format!("{size}|{class:02}|all"), w, &probs);
            add(
                &mut responses,
                format!("{size}|{class:02}|{blk}"),
                w,
                &probs,
            );
            add(&mut responses, format!("{size}|line {line}|all"), w, &probs);
            if bb_check[h] > 0.2 {
                let mixed = probs.iter().any(|(a, _)| a == "#mixed");
                examples
                    .entry(format!("{size}|{class:02}"))
                    .or_default()
                    .push((
                        mixed,
                        format!(
                            "{} on {board_text} ({line}, checks {:.0}%): {}",
                            hand_text(&bb.hands[h]),
                            bb_check[h] * 100.0,
                            mix_text(&probs)
                        ),
                    ));
            }
        }
    }
    let (win, four) = straightness(&bd);
    let bet_freq = bets.get(&format!("{line}|all")).map_or(String::new(), |t| {
        let sizes: Vec<String> = t
            .actions
            .iter()
            .filter(|(a, v)| a.starts_with("bet") && **v / t.weight > 0.005)
            .map(|(a, v)| {
                format!(
                    "{} {:.0}%",
                    a.trim_start_matches("bet "),
                    v / t.weight * 100.0
                )
            })
            .collect();
        format!("check {:.0}%; {}", t.pct("check"), sizes.join(", "))
    });
    let row = format!(
        "| {board_text} | {} | {win}{} | {line} | {:.0}% | {bet_freq} | {expl:.2}% | {secs:.0}s |",
        if suit(bd[0]) == fs && suit(bd[1]) == fs && suit(bd[2]) == fs {
            "flop"
        } else if suit(bd[4]) == fs {
            "river"
        } else {
            "turn"
        },
        if four { " (4 in a window)" } else { "" },
        bb_check_freq * 100.0,
    );
    eprintln!("{row}");
    let mut o = out.lock().unwrap();
    for (k, v) in bets {
        o.bets.entry(k).or_default().merge(v);
    }
    for (k, v) in responses {
        o.responses.entry(k).or_default().merge(v);
    }
    for (k, mut v) in examples {
        // Keep a few per job: mixed ones first.
        v.sort_by_key(|e| !e.0);
        let e = o.examples.entry(k).or_default();
        let mixed: Vec<_> = v.iter().filter(|e| e.0).take(1).cloned().collect();
        let pure: Vec<_> = v.iter().filter(|e| !e.0).take(1).cloned().collect();
        e.extend(mixed);
        e.extend(pure);
    }
    o.per_board.push(row);
    o.expl.push(expl);
}

fn report(o: Out, lines: &[String]) {
    let mean_expl = o.expl.iter().sum::<f64>() / o.expl.len().max(1) as f64;
    let max_expl = o.expl.iter().cloned().fold(0.0, f64::max);
    println!("## Convergence\n");
    println!(
        "Exploitability (mean best-response gain of the two players against the solved strategies, on the sampled ranges, as a share of the river pot): mean {mean_expl:.2}%, worst {max_expl:.2}% over {} solves.\n",
        o.expl.len()
    );

    let frac = |s: &str| -> f64 {
        s.split(' ')
            .nth(1)
            .and_then(|x| x.parse::<f64>().ok())
            .unwrap_or(-1.0)
    };
    let mut bet_labels: Vec<String> = o
        .bets
        .values()
        .flat_map(|t| t.actions.keys().cloned())
        .filter(|a| a.starts_with("bet"))
        .collect();
    bet_labels.sort_by(|a, b| frac(a).total_cmp(&frac(b)).then(a.cmp(b)));
    bet_labels.dedup();
    println!("## The button after the check (% of hands)\n");
    println!(
        "Bet columns are pot fractions (clamped to the legal minimum and merged where sizes collide; `(all-in)` where the size is the stack). Pure: hands playing one action {:.0}% or more; mixed: the rest.\n",
        PURE * 100.0
    );
    println!(
        "| hands | share of range | check | {} | pure check | pure bet | mixed |",
        bet_labels.join(" | ")
    );
    println!(
        "|---|---|---|{}---|---|---|",
        "---|".repeat(bet_labels.len())
    );
    let total_w = o.bets.get("all|all").map_or(1.0, |t| t.weight);
    let bet_row = |name: &str, key: &str| {
        if let Some(t) = o.bets.get(key) {
            let cols: Vec<String> = bet_labels
                .iter()
                .map(|a| format!("{:.0}", t.pct(a)))
                .collect();
            println!(
                "| {name} | {:.1}% | {:.0} | {} | {:.0} | {:.0} | {:.0} |",
                t.weight / total_w * 100.0,
                t.pct("check"),
                cols.join(" | "),
                t.pct("#pure check"),
                t.pct("#pure bet") + t.pct("#pure aggression, mixed sizes"),
                t.pct("#mixed")
            );
        }
    };
    bet_row("all", "all|all");
    for line in lines {
        bet_row(&format!("all, line {line}"), &format!("{line}|all"));
    }
    for (i, c) in CLASSES.iter().enumerate() {
        bet_row(c, &format!("all|{i:02}"));
    }
    println!(
        "\nShare of range: over both lines together. Pure bet includes hands that always bet but split sizes.\n"
    );

    println!("### The button's betting frequency by blocker\n");
    println!("| class | {} |", BLOCKERS.join(" | "));
    println!("|---|---|---|---|");
    for (i, c) in CLASSES.iter().enumerate() {
        let cells: Vec<String> = (0..3)
            .map(|b| match o.bets.get(&format!("blk|{i:02}|{b}")) {
                Some(t) if t.weight > 0.0 => format!("bets {:.0}%", 100.0 - t.pct("check")),
                _ => "–".into(),
            })
            .collect();
        println!("| {c} | {} |", cells.join(" | "));
    }
    println!();

    let sizes: Vec<String> = bet_labels
        .iter()
        .map(|l| l.trim_end_matches(" (all-in)").to_string())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut sizes = sizes;
    sizes.sort_by(|a, b| frac(a).total_cmp(&frac(b)));
    println!("## The big blind facing each bet (% of hands)\n");
    println!(
        "Each hand weighted by how often it checks (its share of the range that faces the bet). Raise ½ and raise pot are the two raise sizes (smaller raises merged into ½, all-in raises into pot)."
    );
    println!();
    for size in &sizes {
        let Some(all) = o.responses.get(&format!("{size}|all|all")) else {
            continue;
        };
        println!("### Facing {size} pot\n");
        println!(
            "| big blind's hand | share | fold | call | raise ½ | raise pot | pure fold | pure call | pure raise | mixed |"
        );
        println!("|---|---|---|---|---|---|---|---|---|---|");
        let row = |name: &str, t: &Tally, share: String| {
            println!(
                "| {name} | {share} | {:.0} | {:.0} | {:.0} | {:.0} | {:.0} | {:.0} | {:.0} | {:.0} |",
                t.pct("fold"),
                t.pct("call"),
                t.pct("raise 0.5"),
                t.pct("raise pot"),
                t.pct("#pure fold"),
                t.pct("#pure call"),
                t.pct("#pure raise") + t.pct("#pure aggression, mixed sizes"),
                t.pct("#mixed"),
            );
        };
        row("all", all, "100%".into());
        for line in lines {
            if let Some(t) = o.responses.get(&format!("{size}|line {line}|all")) {
                row(&format!("all, line {line}"), t, String::new());
            }
        }
        for (i, c) in CLASSES.iter().enumerate() {
            if let Some(t) = o.responses.get(&format!("{size}|{i:02}|all")) {
                row(c, t, format!("{:.1}%", t.weight / all.weight * 100.0));
            }
        }
        println!();
        println!(
            "By blocker (fold / call / raise %, and the blocker group's share of its class):\n"
        );
        println!("| class | {} |", BLOCKERS.join(" | "));
        println!("|---|---|---|---|");
        for (i, c) in CLASSES.iter().enumerate() {
            let Some(class) = o.responses.get(&format!("{size}|{i:02}|all")) else {
                continue;
            };
            let cells: Vec<String> = (0..3)
                .map(|b| match o.responses.get(&format!("{size}|{i:02}|{b}")) {
                    Some(t) if t.weight > 0.0 => format!(
                        "{:.0}/{:.0}/{:.0} ({:.0}%)",
                        t.pct("fold"),
                        t.pct("call"),
                        t.raise(),
                        t.weight / class.weight * 100.0
                    ),
                    _ => "–".into(),
                })
                .collect();
            println!("| {c} | {} |", cells.join(" | "));
        }
        println!();
    }

    println!("## Example hands (exact mixes)\n");
    println!(
        "Hands are written high to low; the board's order is flop, turn, river. A few per class, mixed hands first.\n"
    );
    let mut keys: Vec<&String> = o.examples.keys().collect();
    keys.sort_by(|a, b| {
        let (sa, ca) = a.split_once('|').unwrap();
        let (sb, cb) = b.split_once('|').unwrap();
        let f = |s: &str| if s == "bet" { -2.0 } else { frac(s) };
        f(sa).total_cmp(&f(sb)).then(ca.cmp(cb))
    });
    let mut last = String::new();
    for k in keys {
        let (size, class) = k.split_once('|').unwrap();
        if size != last {
            if size == "bet" {
                println!("### The button after the check\n");
            } else {
                println!("\n### The big blind facing {size} pot\n");
            }
            last = size.to_string();
        }
        let class: usize = class.parse().unwrap();
        let mut ex = o.examples[k].clone();
        ex.sort_by_key(|e| !e.0);
        let mixed: Vec<_> = ex.iter().filter(|e| e.0).take(3).collect();
        let pure: Vec<_> = ex.iter().filter(|e| !e.0).take(1).collect();
        for e in mixed.into_iter().chain(pure) {
            println!("- {}: {}", CLASSES[class], e.1);
        }
    }

    println!("\n## Per board\n");
    println!(
        "| board | flush came | straight windows | line | BB checks | button after the check (bet sizes as pot fractions) | exploitability | solve time |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    let mut rows = o.per_board;
    rows.sort();
    for r in rows {
        println!("{r}");
    }
}
