//! A table that plays hand after hand: seats, stacks, the button and bots.
//!
//! [`Table`] is the game state a host keeps. Seats are played by people or by
//! bots, and a seat can switch between the two between hands. A
//! seat can also be empty, and a person can sit out: each hand is dealt only
//! to the seats in play, so a table of friends can wait for people to join.
//! [`Table::view`] builds what one seat may see, with seats renumbered so
//! that seat is always seat 0, the way a poker client puts you at the bottom.

use ducy::deck::{Card, Deck};

use crate::{
    Action, Awaiting, BettingStructure, Bot, Deal, Event, Hand, HandResult, HiddenDeal,
    LegalActions, Observation, PlayError, Post, Pot, SeatView, Street, TableRules, Variant,
    fallback_action,
    snapshot::{SeatSnapshot, TableSnapshot},
};

/// One seat: who sits there and the bot that plays it when no one does.
pub struct TableSeat {
    /// Shown name.
    pub name: String,
    /// Personality id for a bot, or any id for a person (e.g. "you").
    pub id: String,
    /// Plays the seat when `human` is false. A seat without a bot is always
    /// played by a person.
    pub bot: Option<Box<dyn Bot>>,
    /// The bot's name, shown again when a person gives the seat back.
    pub bot_name: String,
    /// Whether a person plays this seat.
    pub human: bool,
    /// A person who isn't there: they check or fold at once.
    pub away: bool,
    /// A person who isn't dealt in from the next hand on.
    pub sitting_out: bool,
}

impl TableSeat {
    /// A seat for a person.
    pub fn human(name: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            id: id.into(),
            bot: None,
            bot_name: String::new(),
            human: true,
            away: false,
            sitting_out: false,
        }
    }

    /// A seat with no one in it: it isn't dealt in until someone sits down.
    pub fn empty() -> Self {
        Self {
            name: String::new(),
            id: String::new(),
            bot: None,
            bot_name: String::new(),
            human: false,
            away: false,
            sitting_out: false,
        }
    }

    /// Whether no one sits here: no person and no bot.
    pub fn is_empty(&self) -> bool {
        !self.human && self.bot.is_none()
    }

    /// Whether the next hand deals this seat in.
    pub fn plays(&self) -> bool {
        if self.human {
            !self.sitting_out
        } else {
            self.bot.is_some()
        }
    }

    /// A seat played by any bot, shown as `name`.
    pub fn with_bot(name: impl Into<String>, id: impl Into<String>, bot: Box<dyn Bot>) -> Self {
        let name = name.into();
        Self {
            name: name.clone(),
            id: id.into(),
            bot: Some(bot),
            bot_name: name,
            human: false,
            away: false,
            sitting_out: false,
        }
    }
}

/// What a seat may see of the table: its own cards, public chip counts, and
/// other players' cards only once they're shown down. Seat numbers are
/// rotated so the viewer is seat 0 (`hero`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TableView {
    /// Hands dealt so far at the table; this is the current or last one.
    pub hand_number: u64,
    /// `None` once the hand is over.
    pub street: Option<Street>,
    /// The board cards so far, e.g. `"Ah"`.
    pub board: Vec<String>,
    /// Chips in the pot, including this street's bets.
    pub pot: u64,
    /// The bet to call on this street.
    pub current_bet: u64,
    /// The button's seat.
    pub button: usize,
    /// Always 0: the viewer.
    pub hero: usize,
    /// The viewer's real seat number at the table.
    pub seat: usize,
    /// The small blind.
    pub small_blind: u64,
    /// The big blind.
    pub big_blind: u64,
    /// Hole cards per player: 2 for Hold'em, 4 to 6 for Omaha.
    pub hole_cards: usize,
    /// Pot-limit betting (otherwise no-limit).
    pub pot_limit: bool,
    /// The ante each player posts, 0 for none.
    #[cfg_attr(feature = "serde", serde(default))]
    pub ante: u64,
    /// The seat whose turn it is, if the hand is still going.
    pub to_act: Option<usize>,
    /// What the viewer may do, when it's their turn.
    pub legal: Option<LegalActions>,
    /// Every seat, from the viewer round.
    pub seats: Vec<SeatState>,
    /// What has happened in the hand so far, in order.
    pub events: Vec<Event>,
    /// The hand is over.
    pub complete: bool,
    /// The hand went to a showdown.
    pub showdown: bool,
    /// The main pot, then the side pots.
    pub pots: Vec<Pot>,
    /// Everyone left is all-in: the players still in are choosing whether
    /// to run it twice ([`Table::choose_runs`]).
    #[cfg_attr(feature = "serde", serde(default))]
    pub run_choice: bool,
    /// How many times the board is run (1 or 2), once chosen; 0 before. 2
    /// when any pot runs twice: see `pot_runs`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub runs: u8,
    /// How many times each pot runs (1 or 2), main pot first, once chosen;
    /// empty before. A pot run once is won on the first board alone.
    #[cfg_attr(feature = "serde", serde(default))]
    pub pot_runs: Vec<u8>,
    /// Running it twice: the second board, once it's dealt.
    #[cfg_attr(feature = "serde", serde(default))]
    pub second_board: Vec<String>,
    /// This hand is a bomb pot ([`TableRules::bomb_pot`]), e.g. one of a
    /// table's bomb pots every few hands ([`Table::set_bomb_pots`]); its
    /// ante is in the hand's events, while `ante` is the table's.
    #[cfg_attr(feature = "serde", serde(default))]
    pub bomb_pot: bool,
    /// The bomb pot button's seat, at a table with one ([`BombPots::button`])
    /// once the first hand is dealt.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub bomb_button: Option<usize>,
    /// What the house took from the hand, once it's over: the pots' rake
    /// and everyone's time (see [`crate::Rake`]).
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "is_zero"))]
    pub rake: u64,
    /// The house's chips in this hand's main pot, a splash pot
    /// ([`Table::set_splash`], [`Event::Splash`]); 0 for none. Included in
    /// `pot`.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "is_zero"))]
    pub splash: u64,
}

/// Bomb pots at a table (see [`Table::set_bomb_pots`]): every few hands, or
/// when the bomb pot button meets the dealer button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BombPots {
    /// Every this many hands: hand `every`, `2 × every`, … is a bomb pot.
    /// Not used with `button`.
    pub every: u64,
    /// The ante everyone posts in a bomb pot.
    pub ante: u64,
    /// Bomb pots are played on two boards.
    pub double_board: bool,
    /// A bomb pot button instead of every few hands. It starts on the
    /// dealer's seat, so the first hand is a bomb pot, and any hand where
    /// the two buttons are on the same seat is one. After a bomb pot it
    /// moves one player back (the other way to the dealer button), and the
    /// dealer button stays where it is for the next hand. When the player
    /// holding it can't take a button (they left, or sat out), it moves
    /// back to the next one who can.
    #[cfg_attr(feature = "serde", serde(default))]
    pub button: bool,
}

/// One seat as a viewer sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SeatState {
    /// The name shown.
    pub name: String,
    /// Personality id, or the person's id.
    pub id: String,
    /// Whether a person plays the seat.
    pub human: bool,
    /// A person who isn't there right now.
    pub away: bool,
    /// No one sits here.
    #[cfg_attr(feature = "serde", serde(default))]
    pub empty: bool,
    /// A person who sits here but isn't in this hand (or, between hands,
    /// won't be dealt in).
    #[cfg_attr(feature = "serde", serde(default))]
    pub sitting_out: bool,
    /// Chips behind.
    pub stack: u64,
    /// Chips bet on this street.
    pub street_bet: u64,
    /// Folded this hand.
    pub folded: bool,
    /// All in this hand.
    pub all_in: bool,
    /// The viewer's own cards always; anyone else's only once shown down.
    pub cards: Option<Vec<String>>,
    /// Chips won this hand, once it's over.
    pub won: u64,
    /// Net result this hand, once it's over.
    pub net: i64,
    /// What it paid the house this hand, once it's over: its share of the
    /// rake and its time (see [`crate::Rake`]).
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "is_zero"))]
    pub rake: u64,
}

#[cfg(feature = "serde")]
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Hand after hand at one table. Everyone starts with `buy_in` chips, and a
/// player who goes broke is topped back up before the next hand (unless
/// [`Table::set_top_up`] turns that off: then chips carry over and a seat
/// without chips sits out until it gets some). Each hand is
/// dealt to the seats in play ([`TableSeat::plays`]); the hand numbers its
/// players 0, 1, … in seat order, and the table maps them back to seats.
pub struct Table {
    rules: TableRules,
    seats: Vec<TableSeat>,
    stacks: Vec<u64>,
    buy_in: u64,
    button: usize,
    hand: Option<Hand>,
    /// The seat of each of the current hand's players.
    dealt: Vec<usize>,
    hand_number: u64,
    /// Whether `stacks` has taken in the finished hand's result, so a stack
    /// reset between hands isn't overwritten by it.
    synced: bool,
    /// Whether a seat out of chips gets the buy-in again.
    top_up: bool,
    /// Deals come from this seed (and the hand number), so a session can be
    /// replayed, or from fresh system randomness for every hand when `None`
    /// (see [`Table::with_secure_deals`]).
    seed: Option<u64>,
    /// Blinds each seat missed while sitting out: (small, big).
    missed: Vec<(bool, bool)>,
    /// How each seat comes back after sitting out (see [`Table::sit_in`]).
    returning: Vec<Return>,
    /// The seats of the last hand's small and big blinds.
    last_blinds: Option<(usize, usize)>,
    /// Players all-in may choose to run the board twice (cash games).
    run_it_twice: bool,
    /// A bomb pot every few hands, if any.
    bomb_pots: Option<BombPots>,
    /// The bomb pot button's seat ([`BombPots::button`]); `None` until the
    /// first hand with it, which puts it on the dealer.
    bomb_button: Option<usize>,
    /// The last hand was a bomb pot at a table with the bomb pot button: it
    /// moves back one player, and the dealer button stays, this hand.
    after_bomb: bool,
    /// A splash for the next hand dealt ([`Table::set_splash`]), 0 for none.
    next_splash: u64,
}

/// Where the next hand's cards come from.
#[derive(Clone, Copy)]
enum DealFrom {
    /// The table's own shuffle (seeded, or system randomness).
    Random,
    /// A provably fair seed (`fair_deal`).
    #[cfg(feature = "fair-deal")]
    Seed([u8; 32]),
    /// Cards the engine never sees (a trustless shuffle).
    Hidden,
}

/// How a person comes back after sitting out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Return {
    /// Nothing owed: dealt in as usual.
    Ready,
    /// Dealt in at once, posting the blinds they missed.
    Post,
    /// Not dealt in until the big blind reaches them.
    WaitForBigBlind,
    /// Just sat down at a table that's been playing: not dealt in on the
    /// button or the small blind, so they can't play an orbit without
    /// paying a big blind; dealt in at the first hand where they're neither.
    Arriving,
}

impl Table {
    /// A table of `seats` (2 to [`crate::MAX_PLAYERS`]). The first hand
    /// puts the button on seat 0.
    pub fn new(
        rules: TableRules,
        seats: Vec<TableSeat>,
        buy_in: u64,
        seed: u64,
    ) -> Result<Self, PlayError> {
        if seats.len() < 2 || seats.len() > crate::MAX_PLAYERS {
            return Err(PlayError::InvalidPlayerCount);
        }
        if rules.small_blind == 0 || rules.big_blind < rules.small_blind || buy_in < rules.big_blind
        {
            return Err(PlayError::InvalidBlinds);
        }
        let n = seats.len();
        Ok(Self {
            rules,
            seats,
            stacks: vec![buy_in; n],
            buy_in,
            button: n - 1,
            hand: None,
            dealt: Vec::new(),
            hand_number: 0,
            synced: false,
            top_up: true,
            seed: Some(seed),
            missed: vec![(false, false); n],
            run_it_twice: false,
            returning: vec![Return::Ready; n],
            last_blinds: None,
            bomb_pots: None,
            bomb_button: None,
            after_bomb: false,
            next_splash: 0,
        })
    }

    /// Brings a person back after sitting out, from the next hand. If they
    /// missed blinds while out, they either come back at once and post what
    /// they missed (at most one small blind, dead, and one big blind, live),
    /// or, with `wait_for_big_blind`, sit out until the big blind reaches
    /// them and post it then.
    pub fn sit_in(&mut self, seat: usize, wait_for_big_blind: bool) {
        self.seats[seat].sitting_out = false;
        let (sb, bb) = self.missed[seat];
        self.returning[seat] = if !(sb || bb) {
            Return::Ready
        } else if wait_for_big_blind {
            Return::WaitForBigBlind
        } else {
            Return::Post
        };
    }

    /// The blinds `seat` missed while sitting out: (small, big).
    pub fn missed_blinds(&self, seat: usize) -> (bool, bool) {
        self.missed[seat]
    }

    /// Whether `seat` is back but waiting for the big blind to deal them in.
    pub fn waiting_for_big_blind(&self, seat: usize) -> bool {
        self.returning[seat] == Return::WaitForBigBlind
    }

    /// Shuffles every hand from fresh system randomness (the OS, or
    /// `crypto.getRandomValues` in a browser) instead of the seed: use this
    /// whenever people play each other. A seeded table's deals all follow
    /// from one number, so a player who works out the seed from a few hands
    /// they've seen knows every later hand; here each deal is independent.
    pub fn with_secure_deals(mut self) -> Self {
        self.seed = None;
        self
    }

    /// Whether deals come from system randomness rather than a seed.
    pub fn secure_deals(&self) -> bool {
        self.seed.is_none()
    }

    /// The game and blinds in play.
    pub fn rules(&self) -> &TableRules {
        &self.rules
    }

    /// Changes the game or the blinds from the next hand on, e.g. for a game
    /// rotation or a tournament's blind levels. Only between hands.
    pub fn set_rules(&mut self, rules: TableRules) -> Result<(), PlayError> {
        if self.in_hand() {
            return Err(PlayError::IllegalAction);
        }
        rules.validate()?;
        self.rules = rules;
        Ok(())
    }

    /// The button's seat: in the current (or last) hand, or before the first
    /// hand the seat it moves on from.
    pub fn button(&self) -> usize {
        self.button
    }

    /// The seat that would post the big blind if the next hand were dealt
    /// now, or `None` if fewer than two seats would be dealt in.
    pub fn next_big_blind(&self) -> Option<usize> {
        self.next_positions().map(|(_, _, bb)| bb)
    }

    /// The button, small blind and big blind seats if the next hand were
    /// dealt now (with everyone who would play), or `None` if fewer than two
    /// seats would be dealt in.
    pub fn next_positions(&self) -> Option<(usize, usize, usize)> {
        let n = self.seats.len();
        // After a bomb pot with the bomb pot button the dealer stays: the
        // button moves on from the seat before it.
        let stays = self.after_bomb && self.bomb_pots.is_some_and(|b| b.button);
        let from = if stays {
            (self.button + n - 1) % n
        } else {
            self.button
        };
        next_positions(n, from, |s| self.will_play(s))
    }

    /// Someone new has just sat in `seat` (e.g. moved from another table in
    /// a tournament): it owes nothing from whoever sat there before, and it
    /// isn't dealt in on the button or the small blind. A hand that would
    /// put either on it deals without it, so the newcomer can't play an orbit
    /// without paying a big blind (a tournament's dead-button rule); it's
    /// dealt in at the first hand where it's neither.
    pub fn arrive(&mut self, seat: usize) {
        self.missed[seat] = (false, false);
        self.returning[seat] = Return::Arriving;
    }

    /// Whether `seat` sat down and hasn't been dealt in yet (see [`Self::arrive`]).
    pub fn arriving(&self, seat: usize) -> bool {
        self.returning[seat] == Return::Arriving
    }

    /// How many seats the table has.
    pub fn num_seats(&self) -> usize {
        self.seats.len()
    }

    /// Seat `seat`. Panics if there's no such seat.
    pub fn seat(&self, seat: usize) -> &TableSeat {
        &self.seats[seat]
    }

    /// Change who plays a seat. Takes effect at once, so do it between hands
    /// unless the seat should be taken over mid-hand.
    pub fn seat_mut(&mut self, seat: usize) -> &mut TableSeat {
        &mut self.seats[seat]
    }

    /// The current (or last) hand. Its players are numbered 0, 1, … among
    /// the seats dealt in; see [`Self::hand_index`].
    pub fn hand(&self) -> Option<&Hand> {
        self.hand.as_ref()
    }

    /// `seat`'s player number in the current hand, if it was dealt in.
    pub fn hand_index(&self, seat: usize) -> Option<usize> {
        self.dealt.iter().position(|&s| s == seat)
    }

    /// The seats dealt into the current hand, in order.
    pub fn dealt(&self) -> &[usize] {
        &self.dealt
    }

    /// The finished hand's summary for `seat` (its seat numbers are the
    /// hand's player numbers), if `seat` played it.
    pub fn summary(&self, seat: usize) -> Option<crate::HandSummary> {
        self.hand.as_ref()?.summary(self.hand_index(seat)?)
    }

    /// Hands dealt so far.
    pub fn hand_number(&self) -> u64 {
        self.hand_number
    }

    /// Chips behind for `seat`: in the current hand, or between hands.
    pub fn stack(&self, seat: usize) -> u64 {
        match (&self.hand, self.hand_index(seat)) {
            (Some(h), Some(i)) if !self.synced => {
                h.result().map_or_else(|| h.stack(i), |r| r.final_stacks[i])
            }
            _ => self.stacks[seat],
        }
    }

    /// Resets a seat's stack to the buy-in, e.g. when a new person sits down.
    /// Only between hands.
    pub fn reset_stack(&mut self, seat: usize) -> Result<(), PlayError> {
        if self.hand.as_ref().is_some_and(|h| !h.is_complete()) {
            return Err(PlayError::IllegalAction);
        }
        self.sync_stacks();
        self.stacks[seat] = self.buy_in;
        Ok(())
    }

    /// Takes in the finished hand's stacks, once.
    fn sync_stacks(&mut self) {
        if self.synced {
            return;
        }
        if let Some(r) = self.hand.as_ref().and_then(|h| h.result()) {
            for (i, &s) in self.dealt.iter().enumerate() {
                self.stacks[s] = r.final_stacks[i];
            }
            self.synced = true;
        }
    }

    /// Whether a hand is being played (dealt and not over).
    pub fn in_hand(&self) -> bool {
        self.hand.as_ref().is_some_and(|h| !h.is_complete())
    }

    /// Whether a seat out of chips gets the buy-in again before the next
    /// hand (on by default). Off, chips carry over: a seat with none isn't
    /// dealt in until [`Self::add_chips`] gives it some.
    pub fn set_top_up(&mut self, on: bool) {
        self.top_up = on;
    }

    /// Adds chips to a seat that isn't in a hand being played.
    pub fn add_chips(&mut self, seat: usize, amount: u64) -> Result<(), PlayError> {
        if self.in_hand() && self.hand_index(seat).is_some() {
            return Err(PlayError::IllegalAction);
        }
        self.sync_stacks();
        self.stacks[seat] += amount;
        Ok(())
    }

    /// Sets the chips of a seat that isn't in a hand being played.
    pub fn set_stack(&mut self, seat: usize, chips: u64) -> Result<(), PlayError> {
        if self.in_hand() && self.hand_index(seat).is_some() {
            return Err(PlayError::IllegalAction);
        }
        self.sync_stacks();
        self.stacks[seat] = chips;
        Ok(())
    }

    /// Whether `seat` would be dealt into the next hand: someone plays it
    /// and it has chips (or will be topped up).
    fn will_play(&self, seat: usize) -> bool {
        self.seats[seat].plays() && (self.top_up || self.stack(seat) > 0)
    }

    /// How many seats the next hand would deal in.
    pub fn players_in(&self) -> usize {
        (0..self.seats.len()).filter(|&s| self.will_play(s)).count()
    }

    /// Deals the next hand to the seats in play, moving the button to the
    /// next of them and topping up broke players. Fails with fewer than two
    /// players.
    pub fn new_hand(&mut self) -> Result<(), PlayError> {
        self.deal_next(DealFrom::Random)
    }

    /// Like [`Table::new_hand`], with cards the engine never sees (#135): a
    /// trustless shuffle (#134) deals them. Each player's hole cards stay
    /// with that player until showdown, and the board arrives street by
    /// street; the hand waits for them ([`Table::awaiting`]), fed by
    /// [`Table::deal_board`], [`Table::reveal`] and [`Table::forfeit`].
    pub fn new_hand_hidden(&mut self) -> Result<(), PlayError> {
        self.deal_next(DealFrom::Hidden)
    }

    /// What the hand is waiting for from outside, if anything (only with
    /// [`Table::new_hand_hidden`]): board cards, or these seats' hole cards
    /// at showdown (as table seats).
    pub fn awaiting(&self) -> Option<Awaiting> {
        let hand = self.hand.as_ref()?;
        Some(match hand.awaiting()? {
            Awaiting::Board(street) => Awaiting::Board(*street),
            Awaiting::Reveals(players) => {
                Awaiting::Reveals(players.iter().map(|&i| self.dealt[i]).collect())
            }
            Awaiting::RunChoice(players) => {
                Awaiting::RunChoice(players.iter().map(|&i| self.dealt[i]).collect())
            }
        })
    }

    /// Lets players who are all-in with cards to come run it twice: from the
    /// next hand, the hand waits for their choice ([`Awaiting::RunChoice`],
    /// [`Table::choose_runs`]). For cash games.
    pub fn set_run_it_twice(&mut self, on: bool) {
        self.run_it_twice = on;
    }

    /// Whether players may run it twice (see [`Table::set_run_it_twice`]).
    pub fn run_it_twice(&self) -> bool {
        self.run_it_twice
    }

    /// Makes every `every`-th hand a bomb pot from the next hand on: hands
    /// `every`, `2 × every`, … by [`Table::hand_number`]; or, with
    /// [`BombPots::button`], each hand where the bomb pot button meets the
    /// dealer button, the first from the next hand. Everyone posts the ante
    /// and no blinds, and the hand starts on the flop (see
    /// [`TableRules::bomb_pot`]). `None` turns them off. Refused for an
    /// `ante` of 0, or an `every` of 0 without the button.
    pub fn set_bomb_pots(&mut self, bomb_pots: Option<BombPots>) -> Result<(), PlayError> {
        if bomb_pots.is_some_and(|b| b.ante == 0 || (b.every == 0 && !b.button)) {
            return Err(PlayError::InvalidSetup);
        }
        // Turning the button on (again) starts it on the next dealer; any
        // other change leaves the cycle where it is.
        let was = self.bomb_pots.is_some_and(|b| b.button);
        if !bomb_pots.is_some_and(|b| b.button) || !was {
            self.bomb_button = None;
            self.after_bomb = false;
        }
        self.bomb_pots = bomb_pots;
        Ok(())
    }

    /// The bomb pot button's seat, at a table with one
    /// ([`BombPots::button`]) once a hand has been dealt with it.
    pub fn bomb_button(&self) -> Option<usize> {
        self.bomb_button
    }

    /// The bomb pots, if any (see [`Table::set_bomb_pots`]).
    pub fn bomb_pots(&self) -> Option<BombPots> {
        self.bomb_pots
    }

    /// Makes the next hand dealt a splash pot: `amount` chips from the house
    /// go into its main pot before the antes and blinds (see
    /// [`Hand::with_splash`]). Only that hand: the splash is used up when
    /// it's dealt. It can be set during a hand, for the next one; 0 takes
    /// it back.
    pub fn set_splash(&mut self, amount: u64) {
        self.next_splash = amount;
    }

    /// The splash waiting for the next hand (see [`Table::set_splash`]), 0
    /// for none.
    pub fn next_splash(&self) -> u64 {
        self.next_splash
    }

    /// The rules for hand number `hand`: the table's, or a bomb pot's: every
    /// few hands, or with the bomb pot button when `buttons_meet`. Cards
    /// `hidden` from the engine can't make a second board, so those bomb
    /// pots are on one.
    fn rules_for_hand(&self, hand: u64, buttons_meet: bool, hidden: bool) -> TableRules {
        match self.bomb_pots {
            Some(b)
                if (b.button && buttons_meet) || (!b.button && hand.is_multiple_of(b.every)) =>
            {
                self.rules.bomb_pot(b.ante, b.double_board && !hidden)
            }
            _ => self.rules,
        }
    }

    /// The players' choice: run the rest of the board once or twice (see
    /// [`Hand::choose_runs`]).
    pub fn choose_runs(&mut self, runs: u8) -> Result<(), PlayError> {
        self.hand
            .as_mut()
            .ok_or(PlayError::IllegalAction)?
            .choose_runs(runs)?;
        self.finish_if_over();
        Ok(())
    }

    /// While the players choose ([`Awaiting::RunChoice`]): the pots the
    /// choice is for, main pot first, as the table seats that can win each
    /// (see [`Hand::run_pots`]). Empty otherwise.
    pub fn run_pots(&self) -> Vec<Vec<usize>> {
        let Some(hand) = &self.hand else {
            return Vec::new();
        };
        if !matches!(hand.awaiting(), Some(Awaiting::RunChoice(_))) {
            return Vec::new();
        }
        hand.run_pots()
            .into_iter()
            .map(|p| p.into_iter().map(|i| self.dealt[i]).collect())
            .collect()
    }

    /// The players' choice pot by pot, as [`Table::run_pots`] lists them:
    /// 1 to run it once, 2 to run it twice (see [`Hand::choose_pot_runs`]).
    pub fn choose_pot_runs(&mut self, runs: &[u8]) -> Result<(), PlayError> {
        self.hand
            .as_mut()
            .ok_or(PlayError::IllegalAction)?
            .choose_pot_runs(runs)?;
        self.finish_if_over();
        Ok(())
    }

    /// The board cards the hand is waiting for (see [`Hand::deal_board`]).
    pub fn deal_board(&mut self, cards: &[Card]) -> Result<(), PlayError> {
        self.hand
            .as_mut()
            .ok_or(PlayError::IllegalAction)?
            .deal_board(cards)
    }

    /// At showdown, `seat` shows its hidden hole cards (see [`Hand::reveal`]).
    pub fn reveal(&mut self, seat: usize, cards: Deck) -> Result<(), PlayError> {
        let i = self.hand_index(seat).ok_or(PlayError::IllegalAction)?;
        self.hand
            .as_mut()
            .ok_or(PlayError::IllegalAction)?
            .reveal(i, cards)
    }

    /// At showdown, `seat` doesn't show: it can't win (see [`Hand::forfeit`]).
    pub fn forfeit(&mut self, seat: usize) -> Result<(), PlayError> {
        let i = self.hand_index(seat).ok_or(PlayError::IllegalAction)?;
        self.hand
            .as_mut()
            .ok_or(PlayError::IllegalAction)?
            .forfeit(i)
    }

    /// Like [`Table::new_hand`], dealt from a provably fair seed that the
    /// players and the host agreed ([`crate::fair_deal`]). The hole cards go
    /// to the dealt seats in seat order ([`Table::dealt`] once dealt),
    /// so anyone with the seed can check every card. Sit out anyone who
    /// didn't reveal before calling this.
    #[cfg(feature = "fair-deal")]
    pub fn new_hand_from_seed(&mut self, seed: &[u8; 32]) -> Result<(), PlayError> {
        self.deal_next(DealFrom::Seed(*seed))
    }

    fn deal_next(&mut self, from: DealFrom) -> Result<(), PlayError> {
        if self.in_hand() {
            return Err(PlayError::IllegalAction);
        }
        let n = self.seats.len();
        self.sync_stacks();
        // Everyone who could play; people waiting for the big blind are only
        // dealt in when it reaches them.
        let able: Vec<usize> = (0..n).filter(|&s| self.will_play(s)).collect();
        let waiting = |s: usize| self.returning[s] == Return::WaitForBigBlind;
        let arriving = |s: usize| self.returning[s] == Return::Arriving;
        // Who may take the button: not someone waiting, and not a newcomer
        // unless no one else can.
        let mut core: Vec<usize> = able
            .iter()
            .copied()
            .filter(|&s| !waiting(s) && !arriving(s))
            .collect();
        if core.is_empty() {
            core = able.iter().copied().filter(|&s| !waiting(s)).collect();
        }
        if core.is_empty() || able.len() < 2 {
            return Err(PlayError::InvalidPlayerCount);
        }
        // With the bomb pot button, the hand after a bomb pot keeps its
        // dealer (if they can still deal).
        let bomb_button_on = self.bomb_pots.is_some_and(|b| b.button);
        let stay = bomb_button_on && self.after_bomb && core.contains(&self.button);
        let button = if stay {
            self.button
        } else {
            (1..=n)
                .map(|k| (self.button + k) % n)
                .find(|s| core.contains(s))
                .expect("someone is in")
        };
        // The bomb pot button: on the dealer at first; one player back after
        // a bomb pot; and back to the next player who can take a button when
        // its seat can't (they left, or sat out). The other way round the
        // table from the dealer button.
        let back = |from: usize| {
            (1..=n)
                .map(|k| (from + n - k) % n)
                .find(|s| core.contains(s))
                .expect("someone is in")
        };
        let bomb_button = bomb_button_on.then(|| match self.bomb_button {
            None => button,
            Some(b) if self.after_bomb || !core.contains(&b) => back(b),
            Some(b) => b,
        });
        let buttons_meet = bomb_button == Some(button);
        let mut cand = able.clone();
        let (sb, bb) = loop {
            let (sb, bb) = blind_seats(&cand, button);
            // Someone waiting, or just arrived, can't take the small blind:
            // they're skipped this hand (a newcomer only while that leaves
            // two others).
            if waiting(sb) || (arriving(sb) && sb != button && cand.len() > 2) {
                cand.retain(|&s| s != sb);
                continue;
            }
            break (sb, bb);
        };
        let dealt: Vec<usize> = cand
            .into_iter()
            .filter(|&s| !waiting(s) || s == bb)
            .collect();
        if dealt.len() < 2 {
            return Err(PlayError::InvalidPlayerCount);
        }
        let (sb, bb) = if dealt.len() == 2 {
            blind_seats(&dealt, button)
        } else {
            (sb, bb)
        };
        if self.top_up {
            for s in &mut self.stacks {
                if *s == 0 {
                    *s = self.buy_in;
                }
            }
        }
        // A bomb pot has no blinds: nobody misses or posts any, and someone
        // waiting for the big blind goes on waiting.
        let hidden = matches!(from, DealFrom::Hidden);
        let rules = self.rules_for_hand(self.hand_number + 1, buttons_meet, hidden);
        let dealt: Vec<usize> = if rules.bomb_pot {
            dealt.into_iter().filter(|&s| !waiting(s)).collect()
        } else {
            dealt
        };
        if dealt.len() < 2 {
            return Err(PlayError::InvalidPlayerCount);
        }
        // Blinds that passed people sitting out (or waiting) are owed.
        if let Some((last_sb, last_bb)) = self.last_blinds.filter(|_| !rules.bomb_pot) {
            for s in 0..n {
                let present = self.seats[s].human && (self.seats[s].sitting_out || waiting(s));
                if !present || dealt.contains(&s) {
                    continue;
                }
                if passed(last_sb, sb, s, n) {
                    self.missed[s].0 = true;
                }
                if passed(last_bb, bb, s, n) {
                    self.missed[s].1 = true;
                }
            }
        }
        // People coming back post what they missed. On the big blind they owe
        // nothing more; on the small blind it counts for the missed small
        // blind, and a missed big blind makes it up to a full big blind (live).
        let mut posts = Vec::new();
        for (i, &s) in dealt.iter().enumerate().filter(|_| !rules.bomb_pot) {
            let (missed_sb, missed_bb) = self.missed[s];
            let owes = self.returning[s] == Return::Post && (missed_sb || missed_bb);
            if owes && s == sb && missed_bb {
                posts.push(Post {
                    player: i,
                    dead: 0,
                    live: self.rules.big_blind - self.rules.small_blind,
                });
            } else if owes && s != sb && s != bb {
                posts.push(Post {
                    player: i,
                    dead: if missed_sb { self.rules.small_blind } else { 0 },
                    live: if missed_bb { self.rules.big_blind } else { 0 },
                });
            }
            self.missed[s] = (false, false);
            self.returning[s] = Return::Ready;
        }
        self.button = button;
        self.bomb_button = bomb_button;
        self.after_bomb = bomb_button_on && rules.bomb_pot;
        self.last_blinds = Some((sb, bb));
        self.hand_number += 1;
        let stacks: Vec<u64> = dealt.iter().map(|&s| self.stacks[s]).collect();
        let button = dealt.iter().position(|&s| s == self.button).expect("dealt");
        let (variant, players) = (self.rules.variant, dealt.len());
        let splash = self.next_splash;
        self.hand = Some(match from {
            DealFrom::Random => {
                let seed = self.seed.map(|s| s.wrapping_add(self.hand_number * 7919));
                Hand::with_splash(
                    rules,
                    &stacks,
                    button,
                    Deal::random(variant, players, seed)?,
                    &posts,
                    splash,
                )?
            }
            #[cfg(feature = "fair-deal")]
            DealFrom::Seed(seed) => Hand::with_splash(
                rules,
                &stacks,
                button,
                Deal::from_seed(variant, players, &seed)?,
                &posts,
                splash,
            )?,
            DealFrom::Hidden => Hand::with_dealer_splash(
                rules,
                &stacks,
                button,
                &HiddenDeal { players },
                &posts,
                splash,
            )?,
        });
        // Used up by the hand it's in.
        self.next_splash = 0;
        if let Some(h) = &mut self.hand {
            h.offer_run_twice(self.run_it_twice);
        }
        self.dealt = dealt;
        self.synced = false;
        Ok(())
    }

    /// The seat whose turn it is, if a hand is going.
    pub fn to_act(&self) -> Option<usize> {
        self.hand
            .as_ref()
            .and_then(|h| h.to_act())
            .map(|i| self.dealt[i])
    }

    /// Whether the seat to act plays without waiting for a person: a bot, or
    /// a person who is away.
    pub fn auto_to_act(&self) -> bool {
        self.to_act().is_some_and(|s| {
            let seat = &self.seats[s];
            !seat.human || seat.away
        })
    }

    /// Lets the seat to act play if it doesn't need a person: a bot decides,
    /// and an away person checks or folds. Returns whether anyone acted.
    pub fn advance(&mut self) -> Result<bool, PlayError> {
        if !self.auto_to_act() {
            return Ok(false);
        }
        let hand = self.hand.as_mut().ok_or(PlayError::HandComplete)?;
        let i = hand.to_act().ok_or(PlayError::HandComplete)?;
        let obs = hand.observation(i).ok_or(PlayError::HandComplete)?;
        let s = &mut self.seats[self.dealt[i]];
        let action = match (&mut s.bot, s.human) {
            (Some(bot), false) => bot.act(&obs),
            _ => None,
        };
        if action.is_none_or(|a| hand.act(a).is_err()) {
            hand.act(fallback_action(&obs.legal))?;
        }
        self.finish_if_over();
        Ok(true)
    }

    /// Plays `action` for `seat`, which must be the seat to act.
    pub fn act(&mut self, seat: usize, action: Action) -> Result<(), PlayError> {
        let i = self.hand_index(seat);
        let hand = self.hand.as_mut().ok_or(PlayError::HandComplete)?;
        if i.is_none() || hand.to_act() != i {
            return Err(PlayError::IllegalAction);
        }
        hand.act(action)?;
        self.finish_if_over();
        Ok(())
    }

    /// Checks if it can, folds otherwise: for a person who ran out of time.
    pub fn act_default(&mut self, seat: usize) -> Result<(), PlayError> {
        let i = self.hand_index(seat);
        let legal = self
            .hand
            .as_ref()
            .and_then(|h| h.legal_actions())
            .filter(|l| Some(l.seat) == i)
            .ok_or(PlayError::IllegalAction)?;
        self.act(seat, fallback_action(&legal))
    }

    /// Tells the bots how a finished hand went, so they can adapt.
    fn finish_if_over(&mut self) {
        let Some(hand) = &self.hand else { return };
        if !hand.is_complete() {
            return;
        }
        for (i, &seat) in self.dealt.iter().enumerate() {
            if let (Some(bot), Some(summary)) = (self.seats[seat].bot.as_mut(), hand.summary(i)) {
                bot.hand_over(&summary);
            }
        }
    }

    /// What `seat` may see right now, with seats renumbered so `seat` is 0.
    /// Before the first hand there are no cards and no one to act.
    pub fn view(&self, seat: usize) -> TableView {
        let n = self.seats.len();
        let rot = |s: usize| (s + n - seat) % n;
        let order = (0..n).map(|i| (seat + i) % n);
        let Some(hand) = &self.hand else {
            return TableView {
                hand_number: 0,
                street: None,
                board: Vec::new(),
                pot: 0,
                current_bet: 0,
                button: rot(self.button),
                hero: 0,
                seat,
                small_blind: self.rules.small_blind,
                big_blind: self.rules.big_blind,
                hole_cards: self.rules.variant.hole_cards(),
                pot_limit: self.rules.structure == BettingStructure::PotLimit,
                ante: self.rules.ante,
                to_act: None,
                legal: None,
                seats: order
                    .map(|s| {
                        // Someone who won't be dealt in (sitting out, or no chips).
                        let out = self.seats[s].human && !self.will_play(s);
                        self.seat_state(s, self.stacks[s], 0, false, false, None, 0, 0, out)
                    })
                    .collect(),
                events: Vec::new(),
                complete: true,
                showdown: false,
                pots: Vec::new(),
                run_choice: false,
                runs: 0,
                pot_runs: Vec::new(),
                second_board: Vec::new(),
                bomb_pot: false,
                bomb_button: self.bomb_button.map(rot),
                rake: 0,
                splash: 0,
            };
        };
        let result = hand.result();
        let showdown = result.is_some_and(|r| r.showdown);
        // Hand players to rotated seats.
        let seat_of = |i: usize| rot(self.dealt[i]);
        let seats = order
            .map(|s| {
                let Some(i) = self.hand_index(s) else {
                    // Not in this hand: an empty seat, or a person sitting
                    // out (or waiting for the next hand).
                    let stack = self.stack(s);
                    return self.seat_state(
                        s,
                        stack,
                        0,
                        false,
                        false,
                        None,
                        0,
                        0,
                        self.seats[s].human,
                    );
                };
                let shown = s == seat || (showdown && !hand.has_folded(i));
                let mut state = self.seat_state(
                    s,
                    result.map_or(hand.stack(i), |r| r.final_stacks[i]),
                    if result.is_some() {
                        0
                    } else {
                        hand.street_bet(i)
                    },
                    hand.has_folded(i),
                    hand.is_all_in(i),
                    shown.then(|| hand.hole_cards(i)).flatten().map(cards),
                    result.map_or(0, |r| r.payouts[i]),
                    result.map_or(0, |r| r.net[i]),
                    false,
                );
                state.rake = result.and_then(|r| r.rake.get(i).copied()).unwrap_or(0);
                state
            })
            .collect();
        let me = self.hand_index(seat);
        TableView {
            hand_number: self.hand_number,
            street: (!hand.is_complete()).then(|| hand.street()),
            board: hand.board().iter().map(Card::to_string).collect(),
            pot: hand.pot(),
            current_bet: hand.current_bet(),
            button: seat_of(hand.button()),
            hero: 0,
            seat,
            small_blind: self.rules.small_blind,
            big_blind: self.rules.big_blind,
            hole_cards: self.rules.variant.hole_cards(),
            pot_limit: self.rules.structure == BettingStructure::PotLimit,
            ante: self.rules.ante,
            to_act: hand.to_act().map(seat_of),
            legal: hand
                .legal_actions()
                .filter(|l| Some(l.seat) == me)
                .map(|l| LegalActions { seat: 0, ..l }),
            seats,
            events: hand
                .events()
                .iter()
                .map(|e| rotate_event(e, seat_of))
                .collect(),
            complete: hand.is_complete(),
            showdown,
            pots: result.map_or_else(Vec::new, |r| {
                r.pots.iter().map(|p| rotate_pot(p, seat_of)).collect()
            }),
            run_choice: matches!(hand.awaiting(), Some(Awaiting::RunChoice(_))),
            runs: hand.runs(),
            pot_runs: hand.pot_runs().to_vec(),
            second_board: hand.second_board().iter().map(Card::to_string).collect(),
            bomb_pot: hand.rules().bomb_pot,
            bomb_button: self.bomb_button.map(rot),
            rake: result.map_or(0, HandResult::house),
            splash: hand.splash(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn seat_state(
        &self,
        s: usize,
        stack: u64,
        street_bet: u64,
        folded: bool,
        all_in: bool,
        cards: Option<Vec<String>>,
        won: u64,
        net: i64,
        sitting_out: bool,
    ) -> SeatState {
        let seat = &self.seats[s];
        SeatState {
            name: seat.name.clone(),
            id: seat.id.clone(),
            human: seat.human,
            away: seat.human && seat.away,
            empty: seat.is_empty(),
            sitting_out,
            stack,
            street_bet,
            folded,
            all_in,
            cards,
            won,
            net,
            rake: 0,
        }
    }
}

/// The button, small blind and big blind seats of the next hand at a table
/// of `n` seats whose button is on `button`, where `plays` says which seats
/// would be dealt in; `None` if fewer than two would. The button moves to
/// the next seat dealt in; heads-up it posts the small blind and the other
/// player the big, otherwise the two seats after it do.
pub(crate) fn next_positions(
    n: usize,
    button: usize,
    plays: impl Fn(usize) -> bool,
) -> Option<(usize, usize, usize)> {
    let dealt: Vec<usize> = (0..n).filter(|&s| plays(s)).collect();
    if dealt.len() < 2 {
        return None;
    }
    let next_after = |from: usize| {
        (1..=n)
            .map(|k| (from + k) % n)
            .find(|s| dealt.contains(s))
            .expect("two players are in")
    };
    let button = next_after(button);
    let small_blind = if dealt.len() == 2 {
        button
    } else {
        next_after(button)
    };
    Some((button, small_blind, next_after(small_blind)))
}

impl TableView {
    /// What a bot playing the viewer's seat decides from, built from this
    /// view alone: for a bot that sits at a table the way a person does and
    /// sees only what they see (e.g. a club's bot members, which send their
    /// moves as any member does). `None` unless it's the viewer's turn.
    ///
    /// Its seats are the hand's players only, numbered round the table from
    /// the viewer (0), as the hand numbers them but starting with the viewer.
    /// Its rules are the view's with a chip of 1: set the table's chip if it
    /// has one.
    pub fn observation(&self) -> Option<Observation> {
        let legal = self.legal?;
        let street = self.street?;
        let n = self.seats.len();
        let (contributed, _) = crate::hands::contributions(&self.events, n);
        // The hand's players: seats taken and in this hand (a seat out of it
        // sits out, or has no chips in front of it and none in the pot).
        let dealt: Vec<usize> = (0..n)
            .filter(|&s| {
                let x = &self.seats[s];
                !x.empty
                    && !x.sitting_out
                    && (x.stack > 0 || x.all_in || x.folded || contributed[s] > 0)
            })
            .collect();
        let index = |s: usize| dealt.iter().position(|&d| d == s).unwrap_or(s);
        let hole_cards = Deck::parse(&self.seats[0].cards.as_ref()?.join(" ")).ok()?;
        let structure = if self.pot_limit {
            TableRules::pot_limit_omaha(self.small_blind, self.big_blind)
        } else {
            TableRules::no_limit_holdem(self.small_blind, self.big_blind)
        };
        let variant = match self.hole_cards {
            2 => Variant::Holdem,
            h => Variant::Omaha {
                hole_cards: h as u32,
            },
        };
        let mut rules = structure.with_variant(variant).with_ante(self.ante);
        if self.bomb_pot {
            let ante = self.events.iter().find_map(|e| match e {
                Event::Ante { amount, .. } => Some(*amount),
                _ => None,
            });
            // On two boards once a second one shows.
            rules = rules.bomb_pot(
                ante.unwrap_or(self.big_blind),
                !self.second_board.is_empty(),
            );
        }
        Some(Observation {
            seat: 0,
            hole_cards,
            rules,
            street,
            board: self
                .board
                .iter()
                .filter_map(|c| Card::parse(c).ok())
                .collect(),
            button: index(self.button),
            pot: self.pot,
            current_bet: self.current_bet,
            seats: dealt
                .iter()
                .map(|&s| {
                    let x = &self.seats[s];
                    SeatView {
                        stack: x.stack,
                        street_bet: x.street_bet,
                        contributed: contributed[s],
                        folded: x.folded,
                        all_in: x.all_in,
                    }
                })
                .collect(),
            legal: LegalActions { seat: 0, ..legal },
            history: self.events.iter().map(|e| rotate_event(e, index)).collect(),
        })
    }
}

/// The small and big blind seats when `dealt` (seat numbers, in order) are
/// dealt in with the button on `button`, by the hand's rule: heads-up the
/// button posts the small blind, otherwise the next seat does.
fn blind_seats(dealt: &[usize], button: usize) -> (usize, usize) {
    let n = dealt.len();
    let b = dealt.iter().position(|&s| s == button).unwrap_or(0);
    let sb = if n == 2 { b } else { (b + 1) % n };
    (dealt[sb], dealt[(sb + 1) % n])
}

/// Whether moving a blind from seat `from` to seat `to` (round a table of
/// `n` seats) passed seat `s`: `s` is after `from` and no later than `to`.
fn passed(from: usize, to: usize, s: usize, n: usize) -> bool {
    let d = |x: usize| (x + n - from) % n;
    from != to && d(s) != 0 && d(s) <= d(to)
}

fn cards(deck: Deck) -> Vec<String> {
    deck.iter(true).map(|c| c.to_string()).collect()
}

fn rotate_event(e: &Event, rot: impl Fn(usize) -> usize) -> Event {
    let mut e = e.clone();
    match &mut e {
        Event::Ante { seat, .. }
        | Event::SmallBlind { seat, .. }
        | Event::BigBlind { seat, .. }
        | Event::Post { seat, .. }
        | Event::Fold { seat }
        | Event::Check { seat }
        | Event::Call { seat, .. }
        | Event::Bet { seat, .. }
        | Event::Raise { seat, .. }
        | Event::Reveal { seat, .. }
        | Event::Forfeit { seat }
        | Event::Award { seat, .. }
        | Event::Time { seat, .. } => *seat = rot(*seat),
        Event::Splash { .. }
        | Event::Board { .. }
        | Event::Runs { .. }
        | Event::SecondBoard { .. }
        | Event::Rake { .. } => {}
    }
    e
}

fn rotate_pot(p: &Pot, rot: impl Fn(usize) -> usize) -> Pot {
    let mut p = p.clone();
    p.eligible.iter_mut().for_each(|s| *s = rot(*s));
    p.awards.iter_mut().for_each(|a| a.seat = rot(a.seat));
    p
}

impl Return {
    fn name(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Post => "post",
            Self::WaitForBigBlind => "wait_for_big_blind",
            Self::Arriving => "arriving",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "ready" => Self::Ready,
            "post" => Self::Post,
            "wait_for_big_blind" => Self::WaitForBigBlind,
            "arriving" => Self::Arriving,
            _ => return None,
        })
    }
}

impl Table {
    /// The table as saved data, the hand in progress included (see
    /// [`crate::snapshot`]). Bots aren't saved; [`Self::restore`] asks for
    /// them again.
    pub fn snapshot(&self) -> TableSnapshot {
        TableSnapshot {
            rules: self.rules,
            seats: self
                .seats
                .iter()
                .map(|s| SeatSnapshot {
                    name: s.name.clone(),
                    id: s.id.clone(),
                    has_bot: s.bot.is_some(),
                    bot_name: s.bot_name.clone(),
                    human: s.human,
                    away: s.away,
                    sitting_out: s.sitting_out,
                })
                .collect(),
            stacks: self.stacks.clone(),
            buy_in: self.buy_in,
            button: self.button,
            hand: self.hand.as_ref().map(Hand::snapshot),
            dealt: self.dealt.clone(),
            hand_number: self.hand_number,
            synced: self.synced,
            top_up: self.top_up,
            seed: self.seed.map(|s| s.to_string()),
            missed: self.missed.clone(),
            returning: self.returning.iter().map(|r| r.name().into()).collect(),
            last_blinds: self.last_blinds,
            run_it_twice: self.run_it_twice,
            bomb_pots: self.bomb_pots,
            bomb_button: self.bomb_button,
            after_bomb: self.after_bomb,
            next_splash: self.next_splash,
        }
    }

    /// Loads a saved table. `bot(seat)` gives the bot for each seat that had
    /// one; a seat whose bot can't be given back fails the load.
    pub fn restore(
        s: &TableSnapshot,
        mut bot: impl FnMut(usize) -> Option<Box<dyn Bot>>,
    ) -> Result<Self, PlayError> {
        let bad = PlayError::InvalidSnapshot;
        let n = s.seats.len();
        if !(2..=crate::MAX_PLAYERS).contains(&n)
            || [s.stacks.len(), s.missed.len(), s.returning.len()] != [n; 3]
            || s.button >= n
            || s.dealt.iter().any(|&d| d >= n)
            || s.last_blinds.is_some_and(|(a, b)| a >= n || b >= n)
            || s.bomb_button.is_some_and(|b| b >= n)
        {
            return Err(bad);
        }
        s.rules.validate().map_err(|_| bad)?;
        let mut seats = Vec::with_capacity(n);
        for (i, seat) in s.seats.iter().enumerate() {
            let bot = if seat.has_bot {
                Some(bot(i).ok_or(bad)?)
            } else {
                None
            };
            seats.push(TableSeat {
                name: seat.name.clone(),
                id: seat.id.clone(),
                bot,
                bot_name: seat.bot_name.clone(),
                human: seat.human,
                away: seat.away,
                sitting_out: seat.sitting_out,
            });
        }
        let hand = s.hand.as_ref().map(Hand::restore).transpose()?;
        if hand
            .as_ref()
            .is_some_and(|h| h.num_seats() != s.dealt.len())
        {
            return Err(bad);
        }
        let seed = match &s.seed {
            Some(t) => Some(t.parse().map_err(|_| bad)?),
            None => None,
        };
        let returning = s
            .returning
            .iter()
            .map(|r| Return::from_name(r).ok_or(bad))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            rules: s.rules,
            seats,
            stacks: s.stacks.clone(),
            buy_in: s.buy_in,
            button: s.button,
            hand,
            dealt: s.dealt.clone(),
            hand_number: s.hand_number,
            synced: s.synced,
            top_up: s.top_up,
            seed,
            missed: s.missed.clone(),
            returning,
            last_blinds: s.last_blinds,
            run_it_twice: s.run_it_twice,
            bomb_pots: s.bomb_pots,
            bomb_button: s.bomb_button,
            after_bomb: s.after_bomb,
            next_splash: s.next_splash,
        })
    }
}
