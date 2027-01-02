//! Which river bet sizes heads-up PLO wants, and which of them matter
//! (#381):
//!
//!     cargo run --release -p ducy-gto --example plo_river_sizes -- \
//!         --cards cards.bin --blueprint blueprint.bin --spots 60
//!
//! River spots come from the blueprint playing itself to the river; both
//! ranges are sampled from the blueprint (`sample_range`). Each spot is
//! solved with Discounted CFR and no gadget (the river's own equilibrium
//! for those ranges), both players on a wide menu (`--menu`, default bets
//! 0.05, 0.1, 0.15, 0.25, 0.33, 0.5, 0.67, 0.75 and the pot, raises 0.33,
//! 0.5, 0.75 and the pot, then the pot).
//!
//! 1. **Frequencies:** how often each size is chosen, weighted by how often
//!    the spot is reached, split by who bets (the big blind leading, out of
//!    position, or the button betting after a check), the stack-to-pot
//!    ratio, the board, and the bettor's hand strength (the share of the
//!    opponent's range it beats).
//! 2. **Which sizes matter:** the spot is solved again with one size taken
//!    from one player's menu (the other keeps them all), and the value that
//!    player can guarantee (minus what a best response wins against it) is
//!    compared with the full menu's. The loss is what the size is worth.
//!    Short menus are measured the same way.
//!
//! Options: `--spots N` (60), `--hands N` per range (256), `--iterations
//! N` (200), `--threads N` (8), `--ablate N` (spots that also get the
//! ablation solves, default all), `--short A;B` (short menus to test),
//! `--bb N` (100), `--seed N`.

use std::{collections::BTreeMap, sync::Mutex};

use ducy_gto::{
    Game, Rng, Turn,
    holdem::{
        blueprint::Blueprint,
        cards::{Card, rank, suit},
        hunl::{Betting, Hunl, HunlAction, HunlConfig, Size},
    },
    omaha::{
        abstraction::PloAbstraction,
        river::{PloRiverSolver, RiverRange, best_response_value, parse_menu, sample_range},
        showdown::RiverBoard,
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

fn main() {
    let cards = PloAbstraction::load(&std::fs::read(arg("--cards").expect("--cards")).unwrap())
        .expect("a PLO abstraction");
    match cards.config.hole_cards {
        4 => run::<4>(cards),
        5 => run::<5>(cards),
        _ => run::<6>(cards),
    }
}

/// The board's texture, one label each (first that applies).
fn texture(board: &[Card; 5]) -> &'static str {
    let mut ranks = [0u8; 13];
    let mut suits = [0u8; 4];
    for &c in board {
        ranks[rank(c) as usize] += 1;
        suits[suit(c) as usize] += 1;
    }
    let flush = *suits.iter().max().unwrap();
    if ranks.iter().any(|&r| r >= 2) {
        "paired"
    } else if flush >= 4 {
        "four-flush"
    } else if flush == 3 {
        "three-flush"
    } else {
        let mut has = [false; 14];
        for (r, &n) in ranks.iter().enumerate() {
            if n > 0 {
                has[r + 1] = true;
                if r == 12 {
                    has[0] = true;
                }
            }
        }
        let best = (0..=9)
            .map(|lo| (lo..lo + 5).filter(|&r| has[r]).count())
            .max()
            .unwrap();
        match best {
            4.. => "straight-heavy (4 in a window)",
            3 => "straight possible",
            _ => "no straight or flush",
        }
    }
}

fn spr_band(b: &Betting) -> &'static str {
    let spr = b.stack[0].min(b.stack[1]) as f64 / b.pot().max(1) as f64;
    match spr {
        x if x < 1.0 => "SPR < 1",
        x if x < 3.0 => "SPR 1-3",
        x if x < 8.0 => "SPR 3-8",
        _ => "SPR 8+",
    }
}

fn strength_band(s: f64) -> &'static str {
    match s {
        x if x >= 0.95 => "nuts/near (beats 95%+)",
        x if x >= 0.80 => "strong (80-95%)",
        x if x >= 0.50 => "medium (50-80%)",
        _ => "weak (under 50%)",
    }
}

/// Each hand's share of `other`'s weight it beats (ties half), over hands
/// that share no card.
fn strengths(board: &[Card; 5], mine: &RiverRange, other: &RiverRange) -> Vec<f64> {
    let rb = RiverBoard::new(board);
    let so: Vec<u32> = other.hands.iter().map(|h| rb.score(h)).collect();
    let mo: Vec<u64> = other
        .hands
        .iter()
        .map(|h| ducy_gto::holdem::cards::mask(h))
        .collect();
    mine.hands
        .iter()
        .map(|h| {
            let s = rb.score(h);
            let m = ducy_gto::holdem::cards::mask(h);
            let (mut win, mut total) = (0.0, 0.0);
            for j in 0..so.len() {
                if mo[j] & m != 0 {
                    continue;
                }
                let w = other.weights[j] as f64;
                total += w;
                win += w * match s.cmp(&so[j]) {
                    std::cmp::Ordering::Greater => 1.0,
                    std::cmp::Ordering::Equal => 0.5,
                    std::cmp::Ordering::Less => 0.0,
                };
            }
            if total > 0.0 { win / total } else { 0.5 }
        })
        .collect()
}

/// A first bet's or a raise's size as the menu size nearest the pot
/// fraction it really is: a tenth of a small pot clamped up to the minimum
/// bet counts as the size it comes to, not as a tenth.
fn size_name(b: &Betting, sizes: &[f64], to: u64) -> String {
    let f = b.pot_fraction(to);
    let near = sizes
        .iter()
        .min_by(|x, y| (*x - f).abs().total_cmp(&(*y - f).abs()))
        .copied()
        .unwrap_or(f);
    format!("{near}")
}

fn fracs(sizes: &[Size]) -> Vec<f64> {
    sizes
        .iter()
        .filter_map(|s| match s {
            Size::Pot(f) => Some(*f),
            _ => None,
        })
        .collect()
}

/// Weighted counts: `[group][action] = weight`.
type Freq = BTreeMap<String, BTreeMap<String, f64>>;

fn add(f: &mut Freq, group: &str, action: &str, w: f64) {
    *f.entry(group.to_string())
        .or_default()
        .entry(action.to_string())
        .or_default() += w;
}

/// One solve: the tree, the average strategy, and the guaranteed value of
/// each player (chips per pair of hands).
struct Solved {
    solver: PloRiverSolver,
    strategy: Vec<Vec<f32>>,
    guaranteed: [f64; 2],
    exploitability: f64,
}

fn solve(
    board: &[Card; 5],
    root: &Betting,
    configs: [&HunlConfig; 2],
    ranges: &[RiverRange; 2],
    iterations: usize,
) -> Solved {
    let mut solver = PloRiverSolver::for_configs(board, root, configs, &[], ranges.clone());
    solver.run(iterations, None);
    let strategy = solver.average();
    let br = |p: usize| {
        best_response_value(
            &solver.tree,
            board,
            p,
            &ranges[1 - p],
            &strategy,
            &ranges[p],
        )
    };
    let (b0, b1) = (br(0), br(1));
    // Zero-sum: what one player guarantees is minus what a best response
    // against them wins.
    let guaranteed = [-b1, -b0];
    Solved {
        exploitability: (b0 + b1) / 2.0,
        solver,
        strategy,
        guaranteed,
    }
}

#[derive(Default)]
struct Out {
    freq: Freq,
    /// Loss per ablation: (name, player) -> per-spot losses in % of pot.
    loss: BTreeMap<(String, usize), Vec<f64>>,
    expl: Vec<f64>,
    spots: usize,
}

fn run<const H: usize>(cards: PloAbstraction) {
    let bb = num("--bb", 100) as u64;
    let config = HunlConfig::pot_limit_omaha_lean(bb);
    let game = Hunl::<_, H>::with_cards(config.clone(), Some(&cards));
    let bytes = std::fs::read(arg("--blueprint").expect("--blueprint")).unwrap();
    let blueprint = Blueprint::load(&bytes, &game, &cards).expect("a blueprint for this game");
    let spots = num("--spots", 60);
    let ablate = num("--ablate", spots);
    let hands = num("--hands", 256);
    let iterations = num("--iterations", 200);
    let threads = num("--threads", 8);
    let seed = num("--seed", 381) as u64;
    let menu_text = arg("--menu")
        .unwrap_or_else(|| "0.05,0.1,0.15,0.25,0.33,0.5,0.67,0.75,1/0.33,0.5,0.75,1/1".into());
    let menu = parse_menu(&menu_text).expect("--menu");
    let shorts: Vec<String> = arg("--short")
        .unwrap_or_else(|| {
            "0.33,0.75,1/0.5,1/1;0.25,0.5,1/0.5,1/1;0.1,0.33,0.75,1/0.5,1/1;0.5,1/1".into()
        })
        .split(';')
        .map(String::from)
        .collect();
    let mut full = config.clone();
    full.menu.postflop = menu.clone();
    let bet_sizes = fracs(&menu[0]);
    let raise_sizes = fracs(&menu[1.min(menu.len() - 1)]);

    // Spots: the blueprint playing itself to a river decision.
    let mut rng = Rng::new(seed);
    let mut jobs = Vec::new();
    while jobs.len() < spots {
        let mut s = game.sample_chance(&game.root(), &mut rng);
        let mut steps = Vec::new();
        let river = loop {
            match game.turn(&s) {
                Turn::Player(p) => {
                    let node = s.node;
                    let b = game.betting(&s);
                    if b.street == 3 {
                        break Some(node);
                    }
                    let probs = blueprint.probs(node, s.buckets[p][b.street]);
                    let a = rng.sample(&probs);
                    steps.push((node, a));
                    s = game.apply(&s, a);
                }
                _ => break None,
            }
        };
        let Some(bp_root) = river else { continue };
        jobs.push((s.board, steps, bp_root, rng.next_u64(), jobs.len() < ablate));
    }

    let out = Mutex::new(Out::default());
    let next = Mutex::new(0usize);
    let tree = &game.tree;
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let j = {
                        let mut n = next.lock().unwrap();
                        *n += 1;
                        *n - 1
                    };
                    let Some((board, steps, bp_root, job_seed, do_ablate)) = jobs.get(j) else {
                        break;
                    };
                    let root = tree.nodes[*bp_root as usize].betting.clone();
                    let mut rng = Rng::new(*job_seed);
                    let ranges = [0, 1].map(|p| {
                        sample_range(
                            &cards, &blueprint, tree, steps, p, board, 0, hands, None, &mut rng,
                        )
                    });
                    let pot = root.pot() as f64;
                    let base = solve(board, &root, [&full, &full], &ranges, iterations);
                    let mut freq = Freq::new();
                    record(&base, board, &ranges, &bet_sizes, &raise_sizes, &mut freq);
                    let mut losses: Vec<((String, usize), f64)> = Vec::new();
                    if *do_ablate {
                        let mut variants: Vec<(String, Vec<Vec<Size>>)> = Vec::new();
                        for (i, f) in bet_sizes.iter().enumerate() {
                            let mut m = menu.clone();
                            m[0].remove(i);
                            variants.push((format!("without bet {f}"), m));
                        }
                        for (i, f) in raise_sizes.iter().enumerate() {
                            let mut m = menu.clone();
                            m[1].remove(i);
                            variants.push((format!("without raise {f}"), m));
                        }
                        for s in &shorts {
                            variants.push((format!("only {s}"), parse_menu(s).unwrap()));
                        }
                        for (name, m) in variants {
                            let mut cut = config.clone();
                            cut.menu.postflop = m;
                            for p in 0..2 {
                                let mut c = [&full, &full];
                                c[p] = &cut;
                                let r = solve(board, &root, c, &ranges, iterations);
                                let loss = (base.guaranteed[p] - r.guaranteed[p]) / pot * 100.0;
                                losses.push(((name.clone(), p), loss));
                            }
                        }
                    }
                    let mut o = out.lock().unwrap();
                    for (g, acts) in freq {
                        for (a, w) in acts {
                            add(&mut o.freq, &g, &a, w);
                        }
                    }
                    for (k, l) in losses {
                        o.loss.entry(k).or_default().push(l);
                    }
                    o.expl.push(base.exploitability / pot * 100.0);
                    o.spots += 1;
                    eprintln!(
                        "spot {} done ({} so far): pot {}, {}, {}, exploitability {:.3}% of pot",
                        j,
                        o.spots,
                        root.pot(),
                        spr_band(&root),
                        texture(board),
                        base.exploitability / pot * 100.0
                    );
                }
            });
        }
    });
    report::<H>(out.into_inner().unwrap(), &menu_text, hands, iterations, bb);
}

/// Adds the first bets and raises of a solved spot to `freq`, weighted by
/// each hand's range weight and the reach of the node.
fn record(
    s: &Solved,
    board: &[Card; 5],
    ranges: &[RiverRange; 2],
    bet_sizes: &[f64],
    raise_sizes: &[f64],
    freq: &mut Freq,
) {
    let tree = &s.solver.tree;
    let st = &s.strategy;
    let strength = [
        strengths(board, &ranges[0], &ranges[1]),
        strengths(board, &ranges[1], &ranges[0]),
    ];
    let tex = texture(board);
    let spr = spr_band(&tree.nodes[0].betting);
    // Reach of each player's hands at a node, walking from the root.
    let mut reach: Vec<[Vec<f64>; 2]> = vec![[Vec::new(), Vec::new()]; tree.nodes.len()];
    reach[0] = [0, 1].map(|p| ranges[p].weights.iter().map(|&w| w as f64).collect());
    let mut order = vec![0u32];
    while let Some(node) = order.pop() {
        let x = &tree.nodes[node as usize];
        if x.actions.is_empty() {
            continue;
        }
        let q = x.betting.to_act;
        let n = ranges[q].hands.len();
        for (a, &child) in x.children.iter().enumerate() {
            let mut r = reach[node as usize].clone();
            for h in 0..n {
                r[q][h] *= st[node as usize][a * n + h] as f64;
            }
            reach[child as usize] = r;
            order.push(child);
        }
        // Decisions to record: the first bet of the river (the big blind
        // leading at the root, or the button after a check) and the first
        // raise.
        let b = &x.betting;
        let who = if q == 1 {
            "BB (out of position)"
        } else {
            "button (in position)"
        };
        let kind = match (b.raises, node) {
            (0, 0) => Some("lead".to_string()),
            (0, _) => Some("bet after check".to_string()),
            (1, _) => Some("raise".to_string()),
            _ => None,
        };
        let Some(kind) = kind else { continue };
        // Weight of the opponent reaching here: makes a rarely reached node
        // count less.
        let opp: f64 = reach[node as usize][1 - q].iter().sum();
        if opp <= 0.0 {
            continue;
        }
        let sizes = if b.raises == 0 {
            bet_sizes
        } else {
            raise_sizes
        };
        for h in 0..n {
            let w = reach[node as usize][q][h] * opp;
            if w <= 0.0 {
                continue;
            }
            let band = strength_band(strength[q][h]);
            for (a, act) in x.actions.iter().enumerate() {
                let p = st[node as usize][a * n + h] as f64;
                let name = match *act {
                    HunlAction::Bet(to) | HunlAction::Raise(to) => {
                        format!("size {}", size_name(b, sizes, to))
                    }
                    HunlAction::Check => "check".into(),
                    HunlAction::Call => "call".into(),
                    HunlAction::Fold => "fold".into(),
                };
                for g in [
                    format!("{kind}|all"),
                    format!("{kind}|{who}"),
                    format!("{kind}|{spr}"),
                    format!("{kind}|{tex}"),
                    format!("{kind}|{band}"),
                ] {
                    add(freq, &g, &name, w * p);
                }
            }
        }
    }
}

fn report<const H: usize>(o: Out, menu: &str, hands: usize, iterations: usize, bb: u64) {
    println!("# PLO{H} river bet sizes\n");
    println!(
        "{} spots from the blueprint playing itself to the river, {bb} BB. Solve: {iterations} iterations, {hands} hands per range, no gadget, menu `{menu}` (bets / raises / re-raises) for both players.\n",
        o.spots
    );
    let m = o.expl.iter().sum::<f64>() / o.expl.len().max(1) as f64;
    let w = o.expl.iter().cloned().fold(0.0, f64::max);
    println!(
        "Exploitability of the full-menu solves (mean best-response gain of the two players, as % of the river pot): mean {m:.3}%, worst {w:.3}%.\n"
    );
    let frac = |s: &str| -> f64 {
        s.strip_prefix("size ")
            .and_then(|x| x.parse().ok())
            .unwrap_or(99.0)
    };
    for kind in ["lead", "bet after check", "raise"] {
        let groups: Vec<&String> = o
            .freq
            .keys()
            .filter(|g| g.starts_with(&format!("{kind}|")))
            .collect();
        if groups.is_empty() {
            continue;
        }
        let mut sizes: Vec<String> = groups
            .iter()
            .flat_map(|g| o.freq[*g].keys().cloned())
            .filter(|a| a.starts_with("size"))
            .collect();
        sizes.sort_by(|a, b| frac(a).total_cmp(&frac(b)));
        sizes.dedup();
        let passive: &[&str] = if kind == "raise" {
            &["fold", "call"]
        } else {
            &["check"]
        };
        let title = match kind {
            "lead" => "The big blind leading (first to act, out of position)",
            "bet after check" => "The button after a check",
            _ => "Raising a bet (either player)",
        };
        println!("## {title}: % of hands (weighted by how often the spot is reached)\n");
        let mut header: Vec<String> = passive.iter().map(|s| s.to_string()).collect();
        header.extend(
            sizes
                .iter()
                .map(|s| s.trim_start_matches("size ").to_string()),
        );
        println!(
            "| group | weight | {} | sizes used (share of bets) |",
            header.join(" | ")
        );
        println!("|---|---|{}---|", "---|".repeat(header.len()));
        let all_w: f64 = o.freq[&format!("{kind}|all")].values().sum();
        let mut gs = groups.clone();
        gs.sort_by_key(|g| (!g.ends_with("|all"), (*g).clone()));
        for g in gs {
            let acts = &o.freq[g];
            let total: f64 = acts.values().sum();
            let bets: f64 = acts
                .iter()
                .filter(|(a, _)| a.starts_with("size"))
                .map(|(_, v)| v)
                .sum();
            let cols: Vec<String> = passive
                .iter()
                .map(|a| acts.get(*a).copied().unwrap_or(0.0))
                .chain(sizes.iter().map(|a| acts.get(a).copied().unwrap_or(0.0)))
                .map(|v| format!("{:.1}", v / total * 100.0))
                .collect();
            let mut top: Vec<(&String, f64)> = acts
                .iter()
                .filter(|(a, _)| a.starts_with("size"))
                .map(|(a, v)| (a, *v / bets.max(1e-12) * 100.0))
                .collect();
            top.sort_by(|a, b| b.1.total_cmp(&a.1));
            let top: Vec<String> = top
                .iter()
                .filter(|t| t.1 >= 5.0)
                .map(|(a, v)| format!("{} {v:.0}%", a.trim_start_matches("size ")))
                .collect();
            println!(
                "| {} | {:.1}% | {} | {} |",
                g.split_once('|').unwrap().1,
                total / all_w * 100.0,
                cols.join(" | "),
                top.join(", ")
            );
        }
        println!();
    }

    println!("## What each size is worth\n");
    println!(
        "Each spot solved again with a size taken out of one player's menu (the other keeps the full menu). Loss: how much less that player can guarantee, in % of the river pot (mean ± 95% interval over spots; negative values are solve noise). 'only …' rows are short menus for that player.\n"
    );
    println!("| menu change | BB (out of position) loses | button (in position) loses | spots |");
    println!("|---|---|---|---|");
    let names: Vec<String> = {
        let mut v: Vec<String> = o.loss.keys().map(|k| k.0.clone()).collect();
        v.dedup();
        v
    };
    let ci = |x: &[f64]| {
        let n = x.len().max(2) as f64;
        let m = x.iter().sum::<f64>() / n;
        let v = x.iter().map(|y| (y - m).powi(2)).sum::<f64>() / (n - 1.0);
        (m, 1.96 * (v / n).sqrt())
    };
    let mut names = names;
    names.sort_by(|a, b| {
        let key = |s: &str| {
            let kind = if s.starts_with("without bet") {
                0
            } else if s.starts_with("without raise") {
                1
            } else {
                2
            };
            let f = s
                .rsplit(' ')
                .next()
                .and_then(|x| x.parse::<f64>().ok())
                .unwrap_or(0.0);
            (kind, (f * 1000.0) as i64, s.to_string())
        };
        key(a).cmp(&key(b))
    });
    names.dedup();
    for n in names {
        let bbl = o.loss.get(&(n.clone(), 1)).cloned().unwrap_or_default();
        let btn = o.loss.get(&(n.clone(), 0)).cloned().unwrap_or_default();
        let (a, ac) = ci(&bbl);
        let (b, bc) = ci(&btn);
        println!(
            "| {n} | {a:.3} ± {ac:.3} | {b:.3} ± {bc:.3} | {} |",
            bbl.len()
        );
    }
}
