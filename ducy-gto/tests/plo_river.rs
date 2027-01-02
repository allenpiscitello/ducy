use std::{cell::Cell, rc::Rc, sync::Arc};

use ducy_bots::{
    MatchConfig,
    bots::{CallingStation, RandomBot},
    run_match,
};
use ducy_gto::{
    Config, Discount, Game, Mccfr, Rng, Turn,
    holdem::{
        blueprint::Blueprint,
        cards::{Card, mask},
        hunl::{Betting, HuPlo, Hunl, HunlAction, HunlConfig, Size},
        river::RiverTree,
    },
    omaha::{
        abstraction::{PloAbstraction, PloAbstractionConfig},
        bot::PloGtoBot,
        river::{
            PloRiverSolver, PloRiverSolving, RiverRange, best_response_value, parse_menu,
            sample_range, small_river_menu,
        },
    },
};
use ducy_play::{Bot, TableRules, Variant};

/// A small abstraction for `H` hole cards and a briefly trained 10 big
/// blind blueprint.
fn setup_for<const H: usize>() -> (HunlConfig, Arc<PloAbstraction>, Blueprint) {
    let cards = Arc::new(PloAbstraction::build(
        PloAbstractionConfig {
            hole_cards: H,
            // One bucket per class needs four cards; six use a small model.
            preflop: if H == 4 { 0 } else { 16 },
            flop: 8,
            turn: 8,
            river: 8,
            fit_hands: 800,
            equity_samples: 100,
            ..PloAbstractionConfig::default()
        },
        |_| {},
    ));
    let config = HunlConfig::pot_limit_omaha_lean(10);
    let game = Hunl::<_, H>::with_cards(config.clone(), Some(&*cards));
    let mut m = Mccfr::new(
        &game,
        Config {
            seed: 1,
            batch: 256,
            discount: Discount::DCFR,
            prune: None,
        },
    );
    m.run(3000);
    let bp = Blueprint::from_strategy(&game, &*cards, |info, n| {
        m.average_at(&info)
            .unwrap_or_else(|| vec![1.0 / n as f64; n])
    });
    (config, cards, bp)
}

fn setup() -> (HunlConfig, Arc<PloAbstraction>, Blueprint) {
    setup_for::<4>()
}

#[test]
fn river_solves_converge_and_beat_the_blueprint_river() {
    let (config, cards, blueprint) = setup();
    let game = HuPlo::with_cards(config.clone(), Some(&*cards));
    let mut rng = Rng::new(5);
    let mut checked = 0;
    let (mut solved_total, mut plain_total, mut converged) = (0.0, 0.0, 0.0);
    while checked < 4 {
        // The blueprint plays itself to a river decision.
        let mut s = game.sample_chance(&game.root(), &mut rng);
        let mut steps = Vec::new();
        let root = loop {
            match game.turn(&s) {
                Turn::Player(p) => {
                    let b = game.betting(&s);
                    if b.street == 3 {
                        break Some(s.node);
                    }
                    let a = rng.sample(&blueprint.probs(s.node, s.buckets[p][b.street]));
                    steps.push((s.node, a));
                    s = game.apply(&s, a);
                }
                _ => break None,
            }
        };
        let Some(bp_root) = root else { continue };
        checked += 1;
        let bot = 1;
        let mut sample = |player: usize, blocked: u64, first: Option<&[Card]>, n: usize| {
            sample_range(
                &cards, &blueprint, &game.tree, &steps, player, &s.board, blocked, n, first,
                &mut rng,
            )
        };
        let mine = sample(bot, 0, Some(&s.hole[bot][..]), 40);
        let theirs = sample(1 - bot, mask(&s.hole[bot]), None, 40);
        assert_eq!(mine.hands[0], s.hole[bot], "our own hand is hand 0");
        let fresh = sample(1 - bot, 0, None, 80);
        let betting = game.tree.nodes[bp_root as usize].betting.clone();
        let mut solver =
            PloRiverSolver::new(&s.board, &betting, &config, &[], [theirs, mine.clone()]);
        let reference =
            solver.blueprint_strategy(&cards, &s.board, &blueprint, &game.tree, bp_root);
        let target = solver.best_response(1 - bot, &reference);
        solver.set_gadget(1 - bot, target);
        // Exploitability within the solve's own ranges falls as it runs.
        solver.run(1, None);
        let early = solver.average();
        solver.run(150, None);
        let late = solver.average();
        let ranges: [RiverRange; 2] = solver.ranges.clone();
        let br = |strategy| {
            best_response_value(
                &solver.tree,
                &s.board,
                1 - bot,
                &ranges[1],
                strategy,
                &ranges[0],
            )
        };
        assert!(
            br(&late) <= br(&early) + 1e-3,
            "{} vs {}",
            br(&late),
            br(&early)
        );
        converged += br(&early) - br(&late);
        // Against fresh opponent hands: no worse than the blueprint's river.
        solved_total += best_response_value(&solver.tree, &s.board, 1 - bot, &mine, &late, &fresh);
        plain_total +=
            best_response_value(&solver.tree, &s.board, 1 - bot, &mine, &reference, &fresh);
    }
    assert!(converged > 0.05, "the solves gained {converged} chips");
    assert!(
        solved_total <= plain_total + 0.5,
        "solved {solved_total} vs blueprint {plain_total}"
    );
}

#[test]
fn the_bot_solves_rivers_and_plays_legally() {
    solves_rivers_and_plays_legally::<4>(None);
}

#[test]
fn the_plo6_bot_solves_rivers_and_plays_legally() {
    solves_rivers_and_plays_legally::<6>(None);
}

#[test]
fn the_bot_bets_small_on_the_river_legally() {
    let smallest = solves_rivers_and_plays_legally::<4>(Some(small_river_menu()));
    assert!(
        smallest < 0.4,
        "smallest river bet {smallest:.2} of the pot"
    );
}

/// The river menu's sizes are in the bot's tree in real chips, clamped up
/// to the minimum bet and merged where they collide; the opponent keeps the
/// blueprint's sizes.
#[test]
fn river_menu_sizes_are_clamped_and_merged() {
    use HunlAction::*;
    let lean = HunlConfig::pot_limit_omaha_lean(100);
    let solving = PloRiverSolving::new(10).with_menu(small_river_menu());
    // The bot is the button (player 0); the big blind acts first.
    let configs = solving.configs(&lean, 0);
    let bet_sizes = |pot_each: u64| {
        let root = Betting::street_start(3, [150, 150], [pot_each, pot_each], 2);
        let tree = RiverTree::build_for(&root, [&configs[0], &configs[1]], &[]);
        let theirs = tree.nodes[0].actions.clone();
        let mine = tree.nodes[tree.follow(&[Check]).unwrap() as usize]
            .actions
            .clone();
        (theirs, mine)
    };
    // A 12-chip pot: a tenth (1.2) is under the 2-chip minimum bet.
    let (theirs, mine) = bet_sizes(6);
    assert_eq!(theirs, vec![Check, Bet(6), Bet(12)]);
    assert_eq!(mine, vec![Check, Bet(2), Bet(3), Bet(6), Bet(9), Bet(12)]);
    // A 4-chip pot: a tenth, a quarter and a half are all the minimum.
    let (_, mine) = bet_sizes(2);
    assert_eq!(mine, vec![Check, Bet(2), Bet(3), Bet(4)]);
    // Facing a pot bet, the raises are half the pot and the pot after
    // calling (pot 36 + 12 to call = 48).
    let root = Betting::street_start(3, [150, 150], [6, 6], 2);
    let tree = RiverTree::build_for(&root, [&configs[0], &configs[1]], &[]);
    let node = tree.follow(&[Bet(12)]).unwrap() as usize;
    assert_eq!(
        tree.nodes[node].actions,
        vec![Fold, Call, Raise(30), Raise(48)]
    );
}

/// Without a menu the solve is the one it always was, and Hold'em's tree
/// builder gives the same tree both ways.
#[test]
fn no_menu_keeps_the_blueprint_sizes() {
    use HunlAction::*;
    let lean = HunlConfig::pot_limit_omaha_lean(100);
    let solving = PloRiverSolving::new(10);
    assert_eq!(solving.menu, None);
    assert_eq!(solving.configs(&lean, 1), [lean.clone(), lean.clone()]);
    let holdem = HunlConfig::default();
    let root = Betting::street_start(3, [180, 180], [20, 20], 2);
    let path = [Bet(7), Raise(50)];
    assert_eq!(
        RiverTree::build(&root, &holdem, &path),
        RiverTree::build_for(&root, [&holdem, &holdem], &path)
    );
    assert_eq!(
        parse_menu("0.1,0.25,0.5,0.75,1/0.5,1/1").unwrap(),
        small_river_menu()
    );
    assert!(parse_menu("0.5,x").is_err());
}

/// Plays matches with river solving (with `menu` if given) and returns the
/// smallest river bet it made, as a fraction of the pot.
fn solves_rivers_and_plays_legally<const H: usize>(menu: Option<Vec<Vec<Size>>>) -> f64 {
    let (config, cards, blueprint) = setup_for::<H>();
    let game = Hunl::<_, H>::with_cards(config.clone(), Some(&*cards));
    let tree = Arc::new(game.tree);
    let blueprint = Arc::new(blueprint);
    let mut solving = PloRiverSolving::new(30);
    solving.hands = 32;
    solving.menu = menu;
    let me = PloGtoBot::from_parts(config, cards, blueprint, tree, 3).with_river_solving(solving);
    let solves = Rc::new(Cell::new(0));
    let smallest = Rc::new(Cell::new(f64::INFINITY));
    let rules = TableRules::pot_limit_omaha(1, 2).with_variant(Variant::Omaha {
        hole_cards: H as u32,
    });
    let mut bots: Vec<Box<dyn Bot>> = vec![
        Box::new(Watched(me, solves.clone(), smallest.clone())),
        Box::new(CallingStation),
    ];
    let r = run_match(
        &MatchConfig::new(rules, 20, 9)
            .with_starting_stack(20)
            .duplicate(),
        &mut bots,
    )
    .unwrap();
    assert_eq!(r.fallbacks[0], 0);
    bots[1] = Box::new(RandomBot::new(Some(2)));
    let r = run_match(
        &MatchConfig::new(rules, 20, 10)
            .with_starting_stack(33)
            .duplicate(),
        &mut bots,
    )
    .unwrap();
    assert_eq!(r.fallbacks[0], 0);
    assert!(solves.get() > 5, "{} river solves", solves.get());
    smallest.get()
}

/// The bot, sharing its river-solve count and its smallest river bet as a
/// fraction of the pot.
struct Watched(PloGtoBot, Rc<Cell<u32>>, Rc<Cell<f64>>);

impl Bot for Watched {
    fn act(&mut self, obs: &ducy_play::Observation) -> Option<ducy_play::Action> {
        let a = self.0.act(obs);
        self.1.set(self.0.river_solves);
        if obs.street == ducy_play::Street::River
            && let Some(ducy_play::Action::Bet(to)) = a
        {
            let f = to as f64 / obs.pot.max(1) as f64;
            self.2.set(self.2.get().min(f));
        }
        a
    }

    fn hand_over(&mut self, summary: &ducy_play::HandSummary) {
        self.0.hand_over(summary);
    }
}
