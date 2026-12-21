//! Hosting a [`Table`] for people playing from other devices.
//!
//! The host keeps the whole game state; players only send [`Command`]s and
//! receive [`Update`]s built for them, so no one ever receives another
//! player's cards before they're shown down. [`TableHost`] doesn't do any
//! networking: feed it each player's commands and send each [`Outgoing`] it
//! returns to its recipient over whatever connection the app uses.
//!
//! Seat 0 is the host's own seat. Seats marked *open* are for people: an
//! open seat with a bot is played by the bot until someone joins, and an
//! empty one ([`ducy_play::TableSeat::empty`]) isn't dealt in. A person takes the
//! seat at the start of the next hand, and gives it back (to its bot, or
//! empty) when they leave or the host removes them. A person who's away or
//! disconnected sits out, and one who stays disconnected for
//! [`DROP_AFTER_HANDS`] hands is removed. Times are milliseconds from any
//! clock the caller chooses, which keeps the host deterministic.
//!
//! With a bank ([`TableHost::with_bank`]), chips are real: they carry over
//! from hand to hand, people sit down with none, and they ask the host for
//! chips ([`Command::RequestChips`]), who approves or denies each request.
//! A stack after a request must be between the table's minimum and maximum
//! buy-in. Without one, every seat is topped back up to the buy-in.

use ducy::deck::{Card, Deck};

use ducy_play::{Action, Awaiting, BombPots, Bot, PlayError, Table, TableRules, TableView};

use crate::snapshot::{HostSnapshot, PlayerSnapshot, SNAPSHOT_VERSION};

/// Where the next hand's cards come from.
#[derive(Clone, Copy)]
enum DealWith<'a> {
    /// The table's own shuffle.
    Random,
    /// A provably fair seed.
    Seed(&'a [u8; 32]),
    /// A trustless shuffle's deck, made for these players.
    Hidden(&'a [String]),
}

/// A message from a player to the host.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "type", rename_all = "snake_case"))]
pub enum Command {
    /// Take an open seat, or get your seat back after reconnecting with the
    /// same `client_id`.
    Join {
        /// The name shown at the table.
        name: String,
    },
    /// Play an action: "fold", "check", "call", "bet", "raise" or "allin",
    /// with `amount` the street total for a bet or raise. `seq` is the
    /// state the player saw, so a stale or repeated action is rejected.
    Act {
        /// The state number the player acted on.
        seq: u64,
        /// "fold", "check", "call", "bet", "raise" or "allin".
        kind: String,
        /// The street total, for a bet or raise.
        #[cfg_attr(feature = "serde", serde(default))]
        amount: u64,
    },
    /// Sit out of upcoming hands, keeping the seat: no blinds while out,
    /// and the seat is given up after the table's sit-out limit (see
    /// [`TableHost::set_sit_out_limit`]).
    SitOut,
    /// Back after sitting out or being away. Blinds missed while out are
    /// posted at once (one small blind dead, one big blind live), or, with
    /// `wait_for_big_blind`, by waiting until the big blind comes round.
    SitIn {
        /// Wait for the big blind instead of posting missed blinds now.
        #[cfg_attr(feature = "serde", serde(default))]
        wait_for_big_blind: bool,
    },
    /// Give the seat back (to its bot, or empty).
    Leave,
    /// Ask the host for `amount` more chips (0 withdraws the request). The
    /// stack after it must be within the table's buy-in limits.
    RequestChips {
        /// Chips wanted (0 withdraws the request).
        amount: u64,
    },
    /// Everyone left is all-in and the hand asks whether to run it twice:
    /// `yes` to run it twice. It's run twice only if every person still in
    /// says yes (bots go along with them); anyone saying no, or not
    /// answering in time, runs it once.
    RunTwice {
        /// Run it twice.
        yes: bool,
    },
    /// Use your time bank: on your turn, its time is added to your clock.
    /// What you don't use goes back into it when you act (see
    /// [`TIME_BANK_MS`]).
    TimeBank,
}

/// A message from the host to one player.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "type", rename_all = "snake_case"))]
pub enum Update {
    /// You have a seat. You play from the next hand if one is going.
    Welcome {
        /// Your seat number at the table.
        seat: usize,
    },
    /// The table as you see it (you are seat 0), as of state `seq`.
    State {
        /// The state number; send it back with your next action.
        seq: u64,
        /// The table from your seat.
        view: Box<TableView>,
        /// Time left for whoever is acting, if a person is on the clock.
        turn_ms_left: Option<u64>,
        /// Your chips and requests, at a table with a bank.
        #[cfg_attr(
            feature = "serde",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        chips: Option<ChipsView>,
        /// Your seat: sitting out, missed blinds, time left before it's given up.
        #[cfg_attr(
            feature = "serde",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        me: Option<SeatStatus>,
    },
    /// Your command was refused.
    Rejected {
        /// Why, for the player.
        reason: String,
    },
}

/// What a player knows about chips at a table with a bank, sent with each
/// state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChipsView {
    /// The smallest and largest stack a request may bring you to.
    pub min: u64,
    /// See `min`.
    pub max: u64,
    /// Chips you've asked for and the host hasn't answered.
    pub requested: u64,
    /// Chips approved, added before the next hand.
    pub approved: u64,
}

/// A player's own seat, sent with each state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SeatStatus {
    /// Out by choice, timed out or disconnected: not dealt in.
    pub sitting_out: bool,
    /// Back, but waiting for the big blind to be dealt in.
    pub waiting_for_big_blind: bool,
    /// Blinds missed while out, posted on coming back.
    pub missed_small_blind: bool,
    /// See `missed_small_blind`.
    pub missed_big_blind: bool,
    /// Time left before the seat is given up, while out (with a sit-out limit).
    pub out_ms_left: Option<u64>,
    /// Your answer to running it twice, while the hand waits for everyone's
    /// (see [`Command::RunTwice`]); `None` before you answer.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub run_twice: Option<bool>,
    /// Time in your time bank (at a table with a turn clock).
    #[cfg_attr(feature = "serde", serde(default))]
    pub time_bank_ms: u64,
    /// Your time bank is running: it was added to this turn's clock.
    #[cfg_attr(feature = "serde", serde(default))]
    pub time_bank_on: bool,
}

/// A request for chips, for the host to approve or deny.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChipRequest {
    /// The player's seat.
    pub seat: usize,
    /// The player's name.
    pub name: String,
    /// Chips asked for.
    pub amount: u64,
    /// Chips the player has now.
    pub stack: u64,
}

/// Someone who gave their seat back at a table with a bank, and the chips
/// they took with them: their stack plus any chips approved but not yet
/// added. The app returns these to wherever the player's chips came from.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Departure {
    /// Who left.
    pub client_id: String,
    /// The seat they had.
    pub seat: usize,
    /// The chips they took.
    pub chips: u64,
}

/// Chips approved for someone (with a bank) that didn't fit: a top-up is
/// checked against the maximum when it's asked for, and added at the next
/// deal, by which time the player may have won chips. Only enough to reach
/// the maximum is added; the rest is handed back, and the app returns it to
/// wherever the chips came from. The player keeps their seat.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Refund {
    /// The player's client id.
    pub client_id: String,
    /// Their seat at the table.
    pub seat: usize,
    /// The chips handed back.
    pub chips: u64,
}

/// A person at the table and the chips that are theirs: their stack (none
/// yet if they sit down at the next hand) plus chips approved but not yet
/// added. Between hands this is everything they'd leave with; during a hand
/// it leaves out what they've put in the pot.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SeatedPlayer {
    /// Who.
    pub client_id: String,
    /// Their seat.
    pub seat: usize,
    /// Their chips, as above.
    pub chips: u64,
    /// Sits down at the next hand.
    pub pending: bool,
    /// Gives the seat back once this hand is over.
    pub leaving: bool,
}

/// An update and the client it's for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outgoing {
    /// The client it's for.
    pub to: String,
    /// The update.
    pub update: Update,
}

struct Player {
    client_id: String,
    name: String,
    seat: usize,
    connected: bool,
    /// Turns in a row that ran out of time.
    timeouts: u32,
    /// Plays from the next hand (joined mid-hand).
    pending: bool,
    /// Gave the seat back; the bot returns at the next hand.
    leaving: bool,
    /// Hands dealt in a row while disconnected.
    missed: u32,
    /// Chips asked for, not yet answered.
    requested: u64,
    /// Chips approved during a hand they're in, added before the next.
    approved: u64,
    /// Sitting out by choice ([`Command::SitOut`]).
    out_by_choice: bool,
    /// When they last went out (by choice, timing out or disconnecting),
    /// for the sit-out limit.
    out_since: Option<u64>,
    /// Time left in their time bank.
    time_bank_ms: u64,
    /// Owes the table hands (a club's call time, [`TableHost::set_must_play`]):
    /// sitting out or away, they're dealt in anyway and check or fold
    /// ("blinded off"), and aren't removed for it.
    must_play: bool,
}

/// A table's buy-in limits, in chips.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bank {
    min: u64,
    max: u64,
}

/// "Match the stack" at a table with a bank ([`TableHost::set_match_stack`]):
/// a stack after a request may reach a share of the biggest stack at the
/// table when that's more than the table's maximum, never more than `cap`.
/// The most is then `min(cap, max(maximum, percent% of the biggest stack))`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MatchStack {
    /// The share of the biggest stack, 1 to 100 percent.
    pub percent: u32,
    /// The most anyone may have after a request, however big the stacks get:
    /// at least the table's maximum.
    pub cap: u64,
}

impl MatchStack {
    /// The most a stack may reach after a request at a table whose maximum is
    /// `max`, with `biggest` the biggest stack there.
    pub fn most(&self, max: u64, biggest: u64) -> u64 {
        let share = (u128::from(biggest) * u128::from(self.percent) / 100) as u64;
        self.cap.min(max.max(share))
    }
}

/// A table's settings that can change while people sit at it
/// ([`TableHost::change_settings`]): all of them, as they're to be.
/// [`TableHost::settings`] gives the table's own, to change some of them.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TableSettings {
    /// The game, blinds, ante and rake.
    pub rules: TableRules,
    /// The buy-in limits (min, max), at a table with a bank; `None` at one
    /// without. Stacks already at the table stay as they are: only chip
    /// requests from then on are held to them.
    pub buy_in: Option<(u64, u64)>,
    /// Match the stack, with a bank.
    pub match_stack: Option<MatchStack>,
    /// Bomb pots (see [`Table::set_bomb_pots`]).
    pub bomb_pots: Option<BombPots>,
    /// How long a person has to act (0: no limit).
    pub turn_ms: u64,
    /// How long a person may sit out (0: no limit; see
    /// [`TableHost::set_sit_out_limit`]).
    pub sit_out_limit_ms: u64,
}

/// Hands a disconnected person can miss before they're removed.
pub const DROP_AFTER_HANDS: u32 = 3;

/// A full time bank: everyone starts with it. Asking for it
/// ([`Command::TimeBank`]) adds all of it to that turn's clock, and what's
/// left when they act goes back in.
pub const TIME_BANK_MS: u64 = 60_000;

/// Time added back to everyone's time bank each hand, up to [`TIME_BANK_MS`].
pub const TIME_BANK_REFILL_MS: u64 = 5_000;

/// How long players have to show at showdown in a hidden hand, at a table
/// without a turn clock (otherwise they get a turn's time).
pub const REVEAL_MS: u64 = 30_000;

/// Longest the players all-in have to choose whether to run it twice (less
/// at a table with a shorter turn clock); then it's run once.
pub const RUN_CHOICE_MS: u64 = 15_000;

/// Runs a table for the host (seat 0) and remote players.
pub struct TableHost {
    table: Table,
    open: Vec<bool>,
    players: Vec<Player>,
    seq: u64,
    turn_ms: u64,
    deadline: Option<u64>,
    /// Which turn the deadline belongs to: (hand number, events so far).
    turn: Option<(u64, usize)>,
    /// Each seat's id when its bot plays it.
    bot_ids: Vec<String>,
    bank: Option<Bank>,
    /// Match the stack, with a bank.
    match_stack: Option<MatchStack>,
    /// The biggest stack of the people seated, as of the last time no hand
    /// was in play: what match the stack matches.
    biggest: u64,
    /// The host's own chips approved during a hand they're in.
    host_approved: u64,
    /// Whether seat 0 is the host's (see [`Self::without_host`]).
    has_host: bool,
    /// People who left with chips since [`Self::take_departures`].
    departed: Vec<Departure>,
    /// Approved chips over the maximum since [`Self::take_refunds`].
    refunds: Vec<Refund>,
    /// When the table was paused ([`Self::pause`]): its clocks stand still.
    paused_at: Option<u64>,
    /// Milliseconds a person may sit out before the seat is given up (0: no limit).
    sit_out_limit_ms: u64,
    /// Answers so far to running it twice: (seat, yes).
    run_answers: Vec<(usize, bool)>,
    /// A time bank added to this turn's clock: whose (client id), and how much.
    time_bank: Option<(String, u64)>,
    /// Settings for the next hand, changed during this one
    /// ([`Self::change_settings`]).
    pending: Option<TableSettings>,
}

/// Most characters kept from a player's name.
pub const MAX_NAME: usize = 20;

impl TableHost {
    /// Hosts `table`, where seat 0 is the host and `open[s]` says whether
    /// people may take seat `s`. `turn_ms` is how long a person has to act
    /// (0 for no limit).
    pub fn new(table: Table, open: Vec<bool>, turn_ms: u64) -> Result<Self, PlayError> {
        if open.len() != table.num_seats() || open[0] {
            return Err(PlayError::InvalidPlayerCount);
        }
        // A closed seat needs someone to play it.
        if (1..open.len()).any(|s| !open[s] && table.seat(s).is_empty()) {
            return Err(PlayError::InvalidPlayerCount);
        }
        Ok(Self::build(table, open, turn_ms, true))
    }

    /// Hosts `table` with no seat for the host, e.g. a club table the host
    /// runs without playing: every seat is open to people and starts empty,
    /// and chips are real, within `min` to `max` (see [`Self::with_bank`]).
    /// The host only watches: [`Self::host_view`] shows no cards that
    /// haven't been shown down, and the host can't act or take chips.
    pub fn without_host(table: Table, turn_ms: u64, min: u64, max: u64) -> Result<Self, PlayError> {
        if (0..table.num_seats()).any(|s| !table.seat(s).is_empty()) {
            return Err(PlayError::InvalidPlayerCount);
        }
        let open = vec![true; table.num_seats()];
        Self::build(table, open, turn_ms, false).with_bank(min, max)
    }

    fn build(table: Table, open: Vec<bool>, turn_ms: u64, has_host: bool) -> Self {
        let bot_ids = (0..table.num_seats())
            .map(|s| table.seat(s).id.clone())
            .collect();
        Self {
            table,
            open,
            players: Vec::new(),
            seq: 0,
            turn_ms,
            deadline: None,
            turn: None,
            bot_ids,
            bank: None,
            match_stack: None,
            biggest: 0,
            host_approved: 0,
            has_host,
            departed: Vec::new(),
            refunds: Vec::new(),
            sit_out_limit_ms: 0,
            time_bank: None,
            paused_at: None,
            run_answers: Vec::new(),
            pending: None,
        }
    }

    /// Makes chips real: stacks carry over, people sit down with no chips,
    /// and they ask the host for chips (see [`Command::RequestChips`]). A
    /// stack after a request must be from `min` to `max` chips. The host
    /// keeps the stack the table was made with.
    pub fn with_bank(mut self, min: u64, max: u64) -> Result<Self, PlayError> {
        if min == 0 || max < min {
            return Err(PlayError::InvalidSetup);
        }
        self.table.set_top_up(false);
        // Empty seats hold no chips (seat 0 too, without a host).
        let first = usize::from(self.has_host);
        for seat in first..self.table.num_seats() {
            if self.table.seat(seat).is_empty() {
                self.table.set_stack(seat, 0)?;
            }
        }
        self.bank = Some(Bank { min, max });
        Ok(self)
    }

    /// The buy-in limits, with a bank.
    pub fn buy_in_limits(&self) -> Option<(u64, u64)> {
        self.bank.map(|b| (b.min, b.max))
    }

    /// Match the stack (see [`MatchStack`]), or `None` for the table's own
    /// maximum. Needs a bank, a share of 1 to 100 percent and a cap of at
    /// least the maximum.
    pub fn set_match_stack(&mut self, m: Option<MatchStack>) -> Result<(), PlayError> {
        if let Some(m) = m {
            let bank = self.bank.ok_or(PlayError::InvalidSetup)?;
            if m.percent == 0 || m.percent > 100 || m.cap < bank.max {
                return Err(PlayError::InvalidSetup);
            }
        }
        self.match_stack = m;
        self.note_biggest();
        Ok(())
    }

    /// Match the stack, if the table has it.
    pub fn match_stack(&self) -> Option<MatchStack> {
        self.match_stack
    }

    /// The most a stack may reach after a request now, with a bank: the
    /// maximum, or with match the stack, what the biggest stack allows.
    pub fn buy_in_max(&self) -> Option<u64> {
        let bank = self.bank?;
        Some(
            self.match_stack
                .map_or(bank.max, |m| m.most(bank.max, self.biggest)),
        )
    }

    /// Takes the biggest stack of the people seated (the host's seat too,
    /// when there is one), between hands.
    fn note_biggest(&mut self) {
        if self.table.in_hand() {
            return;
        }
        let host = self.has_host.then(|| self.table.stack(0));
        self.biggest = self
            .players
            .iter()
            .filter(|p| !p.pending)
            .map(|p| self.table.stack(p.seat))
            .chain(host)
            .max()
            .unwrap_or(0);
    }

    /// Requests for chips waiting for the host, oldest seat first.
    pub fn chip_requests(&self) -> Vec<ChipRequest> {
        let mut out: Vec<ChipRequest> = self
            .players
            .iter()
            .filter(|p| p.requested > 0 && !p.leaving)
            .map(|p| ChipRequest {
                seat: p.seat,
                name: p.name.clone(),
                amount: p.requested,
                stack: self.table.stack(p.seat) + p.approved,
            })
            .collect();
        out.sort_by_key(|r| r.seat);
        out
    }

    /// Approves the request from `seat`: the chips are added now, or before
    /// the next hand if the player is in this one.
    pub fn approve_chips(&mut self, seat: usize, now: u64) -> Vec<Outgoing> {
        let Some(i) = self.players.iter().position(|p| p.seat == seat) else {
            return Vec::new();
        };
        let amount = std::mem::take(&mut self.players[i].requested);
        if amount == 0 {
            return Vec::new();
        }
        // In this hand, or not seated until the next one: added then.
        if self.playing(seat) || self.players[i].pending {
            self.players[i].approved += amount;
        } else {
            let _ = self.table.add_chips(seat, amount);
        }
        self.changed(now)
    }

    /// Denies the request from `seat`.
    pub fn deny_chips(&mut self, seat: usize, now: u64) -> Vec<Outgoing> {
        let Some(p) = self.players.iter_mut().find(|p| p.seat == seat) else {
            return Vec::new();
        };
        if p.requested == 0 {
            return Vec::new();
        }
        p.requested = 0;
        self.changed(now)
    }

    /// The host adds chips to their own seat, within the limits: now, or
    /// before the next hand if they're in this one.
    pub fn host_chips(&mut self, amount: u64, now: u64) -> Result<Vec<Outgoing>, PlayError> {
        if !self.has_host {
            return Err(PlayError::IllegalAction);
        }
        let stack = self.table.stack(0) + self.host_approved;
        self.check_request(stack, amount)?;
        if self.playing(0) {
            self.host_approved += amount;
        } else {
            self.table.add_chips(0, amount)?;
        }
        Ok(self.changed(now))
    }

    /// Chips the host has had approved for the next hand.
    pub fn host_pending_chips(&self) -> u64 {
        self.host_approved
    }

    /// Whether `seat` is in the hand being played.
    fn playing(&self, seat: usize) -> bool {
        self.table.in_hand() && self.table.hand_index(seat).is_some()
    }

    /// The limits a chip request is held to now, with a bank: the minimum,
    /// and the most a stack may reach. With new settings waiting for the
    /// next hand, theirs: chips asked for during a hand are added then.
    fn request_limits(&self) -> Option<(u64, u64)> {
        let (bank, m) = match &self.pending {
            Some(p) => (p.buy_in.map(|(min, max)| Bank { min, max }), p.match_stack),
            None => (self.bank, self.match_stack),
        };
        let bank = bank?;
        Some((
            bank.min,
            m.map_or(bank.max, |m| m.most(bank.max, self.biggest)),
        ))
    }

    /// Whether a stack of `stack` may ask for `amount` more.
    fn check_request(&self, stack: u64, amount: u64) -> Result<(), PlayError> {
        let (min, most) = self.request_limits().ok_or(PlayError::IllegalAction)?;
        let after = stack + amount;
        if amount == 0 || after < min || after > most {
            return Err(PlayError::IllegalAction);
        }
        Ok(())
    }

    /// The table being hosted.
    pub fn table(&self) -> &Table {
        &self.table
    }

    /// Changes the game or the blinds from the next hand on (a game rotation,
    /// say), and sends everyone the new view. Only between hands; see
    /// [`Table::set_rules`].
    pub fn set_rules(&mut self, rules: TableRules, now: u64) -> Result<Vec<Outgoing>, PlayError> {
        self.table.set_rules(rules)?;
        Ok(self.changed(now))
    }

    /// A bomb pot every few hands, or none (see [`Table::set_bomb_pots`]).
    pub fn set_bomb_pots(
        &mut self,
        bomb_pots: Option<ducy_play::BombPots>,
        now: u64,
    ) -> Result<Vec<Outgoing>, PlayError> {
        self.table.set_bomb_pots(bomb_pots)?;
        Ok(self.changed(now))
    }

    /// Makes the next hand dealt a splash pot of `amount` chips from the
    /// house, 0 for none (see [`Table::set_splash`]). The hand's events
    /// start with [`ducy_play::Event::Splash`], so everyone sees it before
    /// the cards.
    pub fn set_splash(&mut self, amount: u64) {
        self.table.set_splash(amount);
    }

    /// The table's settings now (not any waiting for the next hand).
    pub fn settings(&self) -> TableSettings {
        TableSettings {
            rules: *self.table.rules(),
            buy_in: self.buy_in_limits(),
            match_stack: self.match_stack,
            bomb_pots: self.table.bomb_pots(),
            turn_ms: self.turn_ms,
            sit_out_limit_ms: self.sit_out_limit_ms,
        }
    }

    /// Settings waiting for the next hand ([`Self::change_settings`]), if any.
    pub fn pending_settings(&self) -> Option<&TableSettings> {
        self.pending.as_ref()
    }

    /// Changes the table's settings with people at it, from the next hand:
    /// during a hand they wait until it's over (the hand in play keeps its
    /// own); between hands they take effect at once. A later change replaces
    /// one still waiting. No one's chips move: stacks under a new minimum or
    /// over a new maximum stay as they are, and only chip requests from then
    /// on are held to the new limits (during the hand too: chips asked for
    /// then are added at the next one). Refused, changing nothing, for
    /// settings the table can't play, or buy-in limits at a table without a
    /// bank (or none at one with a bank).
    pub fn change_settings(
        &mut self,
        settings: TableSettings,
        now: u64,
    ) -> Result<Vec<Outgoing>, PlayError> {
        self.check_settings(&settings)?;
        self.pending = Some(settings);
        // Between hands, changed() takes them in now.
        Ok(self.changed(now))
    }

    /// Whether this table can take `s`.
    fn check_settings(&self, s: &TableSettings) -> Result<(), PlayError> {
        s.rules.validate()?;
        match (s.buy_in, self.bank) {
            (None, None) => {}
            (Some((min, max)), Some(_)) if min > 0 && max >= min => {}
            _ => return Err(PlayError::InvalidSetup),
        }
        if let Some(m) = s.match_stack {
            let max = s.buy_in.map_or(0, |(_, max)| max);
            if s.buy_in.is_none() || m.percent == 0 || m.percent > 100 || m.cap < max {
                return Err(PlayError::InvalidSetup);
            }
        }
        if s.bomb_pots
            .is_some_and(|b| b.ante == 0 || (b.every == 0 && !b.button))
        {
            return Err(PlayError::InvalidSetup);
        }
        Ok(())
    }

    /// Takes in the settings waiting for the next hand, between hands.
    fn apply_pending(&mut self) {
        if self.table.in_hand() {
            return;
        }
        let Some(s) = self.pending.take() else {
            return;
        };
        // Checked when they were given (or restored), so none of this fails.
        let _ = self.table.set_rules(s.rules);
        if s.bomb_pots != self.table.bomb_pots() {
            let _ = self.table.set_bomb_pots(s.bomb_pots);
        }
        self.bank = s.buy_in.map(|(min, max)| Bank { min, max });
        self.match_stack = s.match_stack;
        self.turn_ms = s.turn_ms;
        self.sit_out_limit_ms = s.sit_out_limit_ms;
    }

    /// The current state number; it goes up whenever anything changes.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Whether the host plays seat 0 (else seat 0 is anyone's).
    pub fn has_host(&self) -> bool {
        self.has_host
    }

    /// The host's own view (seat 0). Without a host seat, a spectator's view
    /// from seat 0: no one's cards until they're shown down, and nothing to
    /// act on.
    pub fn host_view(&self) -> TableView {
        let mut view = self.table.view(0);
        if !self.has_host {
            view.legal = None;
            let s = &mut view.seats[0];
            if !view.showdown || s.folded {
                s.cards = None;
            }
        }
        view
    }

    /// People at the table and their chips (see [`SeatedPlayer`]).
    pub fn seated(&self) -> Vec<SeatedPlayer> {
        self.players
            .iter()
            .map(|p| SeatedPlayer {
                client_id: p.client_id.clone(),
                seat: p.seat,
                chips: if p.pending {
                    0
                } else {
                    self.table.stack(p.seat)
                } + p.approved,
                pending: p.pending,
                leaving: p.leaving,
            })
            .collect()
    }

    /// People who left with chips since the last call, oldest first.
    pub fn take_departures(&mut self) -> Vec<Departure> {
        std::mem::take(&mut self.departed)
    }

    /// Approved chips that didn't fit under the table maximum at the deal,
    /// since the last call, oldest first (see [`Refund`]).
    pub fn take_refunds(&mut self) -> Vec<Refund> {
        std::mem::take(&mut self.refunds)
    }

    /// Time left for the person acting, if any.
    pub fn turn_ms_left(&self, now: u64) -> Option<u64> {
        let now = self.clock(now);
        self.deadline.map(|d| d.saturating_sub(now))
    }

    /// The time on the table's clocks: `now`, or while paused, the moment it
    /// was paused.
    fn clock(&self, now: u64) -> u64 {
        self.paused_at.unwrap_or(now)
    }

    /// Stops the table's clocks, e.g. while the host can't reach anyone: no
    /// turn runs out and no one's sit-out time counts until
    /// [`Self::resume`]. Play itself isn't blocked; the app decides whether
    /// to deal or let bots act meanwhile. A restored table starts paused.
    pub fn pause(&mut self, now: u64) {
        self.paused_at.get_or_insert(now);
    }

    /// Starts the clocks again where they stopped, and sends everyone the
    /// time left.
    pub fn resume(&mut self, now: u64) -> Vec<Outgoing> {
        let Some(at) = self.paused_at.take() else {
            return Vec::new();
        };
        let gap = now.saturating_sub(at);
        if let Some(d) = &mut self.deadline {
            *d += gap;
        }
        for p in &mut self.players {
            if let Some(t) = &mut p.out_since {
                *t += gap;
            }
        }
        self.updates(now)
    }

    /// Whether the clocks are stopped (see [`Self::pause`]).
    pub fn is_paused(&self) -> bool {
        self.paused_at.is_some()
    }

    /// The whole table as saved data at time `now`, the hand in progress
    /// included, for [`Self::restore`]. See [`crate::snapshot`].
    pub fn snapshot(&self, now: u64) -> HostSnapshot {
        let now = self.clock(now);
        HostSnapshot {
            version: SNAPSHOT_VERSION,
            table: self.table.snapshot(),
            open: self.open.clone(),
            players: self
                .players
                .iter()
                .map(|p| PlayerSnapshot {
                    client_id: p.client_id.clone(),
                    name: p.name.clone(),
                    seat: p.seat,
                    timeouts: p.timeouts,
                    pending: p.pending,
                    leaving: p.leaving,
                    missed: p.missed,
                    requested: p.requested,
                    approved: p.approved,
                    out_by_choice: p.out_by_choice,
                    out_ms: p.out_since.map(|t| now.saturating_sub(t)),
                    time_bank_ms: p.time_bank_ms,
                    must_play: p.must_play,
                })
                .collect(),
            seq: self.seq,
            turn_ms: self.turn_ms,
            turn_ms_left: self.deadline.map(|d| d.saturating_sub(now)),
            turn: self.turn,
            bot_ids: self.bot_ids.clone(),
            bank: self.bank.map(|b| (b.min, b.max)),
            match_stack: self.match_stack,
            biggest: self.biggest,
            host_approved: self.host_approved,
            has_host: self.has_host,
            departed: self.departed.clone(),
            refunds: self.refunds.clone(),
            sit_out_limit_ms: self.sit_out_limit_ms,
            time_bank: self.time_bank.clone(),
            pending: self.pending.clone(),
        }
    }

    /// Loads a saved table at time `now`, paused (see [`Self::pause`]):
    /// call [`Self::resume`] once players are back. No one is connected yet;
    /// people keep their seats and get them back by joining again with the
    /// same id (or name), and until then they're waited for, not folded.
    /// `bot(id)` gives the bot for each seat that had one, by its id.
    pub fn restore(
        s: &HostSnapshot,
        now: u64,
        mut bot: impl FnMut(&str) -> Option<Box<dyn Bot>>,
    ) -> Result<Self, PlayError> {
        let bad = PlayError::InvalidSnapshot;
        if s.version != SNAPSHOT_VERSION {
            return Err(bad);
        }
        let n = s.table.seat_count();
        if s.open.len() != n || s.bot_ids.len() != n || s.players.iter().any(|p| p.seat >= n) {
            return Err(bad);
        }
        let table = Table::restore(&s.table, |seat| bot(&s.bot_ids[seat]))?;
        let bank = match s.bank {
            Some((min, max)) if min == 0 || max < min => return Err(bad),
            b => b.map(|(min, max)| Bank { min, max }),
        };
        let match_stack = match (s.match_stack, bank) {
            (None, _) => None,
            (Some(m), Some(b)) if (1..=100).contains(&m.percent) && m.cap >= b.max => Some(m),
            _ => return Err(bad),
        };
        let players = s
            .players
            .iter()
            .map(|p| Player {
                client_id: p.client_id.clone(),
                name: p.name.clone(),
                seat: p.seat,
                connected: false,
                timeouts: p.timeouts,
                pending: p.pending,
                leaving: p.leaving,
                missed: p.missed,
                requested: p.requested,
                approved: p.approved,
                out_by_choice: p.out_by_choice,
                out_since: p.out_ms.map(|ms| now.saturating_sub(ms)),
                time_bank_ms: p.time_bank_ms.min(TIME_BANK_MS),
                must_play: p.must_play,
            })
            .collect();
        let mut host = Self {
            table,
            open: s.open.clone(),
            players,
            seq: s.seq,
            turn_ms: s.turn_ms,
            deadline: s.turn_ms_left.map(|ms| now + ms),
            turn: s.turn,
            bot_ids: s.bot_ids.clone(),
            bank,
            match_stack,
            biggest: s.biggest,
            host_approved: s.host_approved,
            has_host: s.has_host,
            departed: s.departed.clone(),
            refunds: s.refunds.clone(),
            sit_out_limit_ms: s.sit_out_limit_ms,
            paused_at: Some(now),
            // Answers to running it twice aren't saved: they're asked again.
            run_answers: Vec::new(),
            time_bank: s.time_bank.clone(),
            pending: None,
        };
        // Settings waiting for the next hand, as a change would check them.
        if let Some(p) = &s.pending {
            host.check_settings(p).map_err(|_| bad)?;
            host.pending = Some(p.clone());
        }
        Ok(host)
    }

    /// Whether the seat to act plays without waiting for a person, so the
    /// host should call [`Self::advance`] (after a short pause, for pacing).
    pub fn auto_to_act(&self) -> bool {
        self.table.auto_to_act()
    }

    /// Seats people can still take.
    pub fn open_seats(&self) -> usize {
        (0..self.open.len()).filter(|&s| self.seat_free(s)).count()
    }

    fn seat_free(&self, s: usize) -> bool {
        self.open[s] && !self.players.iter().any(|p| p.seat == s)
    }

    /// Handles a command from `client_id`.
    pub fn handle(&mut self, client_id: &str, command: Command, now: u64) -> Vec<Outgoing> {
        let reject = |reason: &str| {
            vec![Outgoing {
                to: client_id.to_string(),
                update: Update::Rejected {
                    reason: reason.to_string(),
                },
            }]
        };
        let idx = self.players.iter().position(|p| p.client_id == client_id);
        match (command, idx) {
            (Command::Join { .. }, Some(i)) => {
                // Reconnecting: same seat, back in action (unless they chose
                // to sit out).
                let p = &mut self.players[i];
                p.connected = true;
                p.timeouts = 0;
                if !p.out_by_choice {
                    p.out_since = None;
                }
                let seat = p.seat;
                let pending = p.pending;
                if !pending {
                    self.table.seat_mut(seat).away = false;
                }
                self.welcome_and_update(client_id, seat, now)
            }
            (Command::Join { name }, None) => {
                let name: String = name.trim().chars().take(MAX_NAME).collect();
                // Someone who closed their tab comes back on a new connection:
                // a disconnected player with the same name gets their seat back.
                if let Some(i) = self.players.iter().position(|p| {
                    !p.connected
                        && !p.leaving
                        && !name.is_empty()
                        && p.name.eq_ignore_ascii_case(&name)
                }) {
                    self.players[i].client_id = client_id.to_string();
                    return self.handle(client_id, Command::Join { name }, now);
                }
                let Some(seat) = (0..self.open.len()).find(|&s| self.seat_free(s)) else {
                    return reject("the table is full");
                };
                let name = if name.is_empty() {
                    format!("Player {seat}")
                } else {
                    name
                };
                let pending = self.table.in_hand();
                self.players.push(Player {
                    client_id: client_id.to_string(),
                    name: name.clone(),
                    seat,
                    connected: true,
                    timeouts: 0,
                    pending,
                    leaving: false,
                    missed: 0,
                    requested: 0,
                    approved: 0,
                    out_by_choice: false,
                    out_since: None,
                    time_bank_ms: TIME_BANK_MS,
                    must_play: false,
                });
                if !pending {
                    self.take_seat(seat, name);
                }
                self.welcome_and_update(client_id, seat, now)
            }
            (_, None) => reject("join the table first"),
            (Command::Act { seq, kind, amount }, Some(i)) => {
                let p = &self.players[i];
                if p.pending || p.leaving {
                    return reject("you're not in this hand");
                }
                if seq != self.seq {
                    return reject("stale action");
                }
                let Some(action) = parse_action(&kind, amount) else {
                    return reject("unknown action");
                };
                let seat = p.seat;
                match self.table.act(seat, action) {
                    Ok(()) => {
                        self.players[i].timeouts = 0;
                        self.changed(now)
                    }
                    Err(_) => reject("illegal action"),
                }
            }
            (Command::SitOut, Some(i)) => {
                let clock = self.clock(now);
                let p = &mut self.players[i];
                p.out_by_choice = true;
                p.out_since.get_or_insert(clock);
                let (seat, pending, must_play) = (p.seat, p.pending, p.must_play);
                // Out from the next hand; between hands, at once. Owing the
                // table hands, they're blinded off instead (deal_next).
                if !pending && !must_play && !self.table.in_hand() {
                    self.table.seat_mut(seat).sitting_out = true;
                }
                self.changed(now)
            }
            (Command::SitIn { wait_for_big_blind }, Some(i)) => {
                let p = &mut self.players[i];
                p.timeouts = 0;
                p.out_by_choice = false;
                p.out_since = None;
                let seat = p.seat;
                if !p.pending && !p.leaving {
                    self.table.seat_mut(seat).away = false;
                    self.table.sit_in(seat, wait_for_big_blind);
                }
                self.changed(now)
            }
            (Command::TimeBank, Some(i)) => {
                let p = &self.players[i];
                let mine = self.table.to_act() == Some(p.seat) && !p.pending;
                let Some(deadline) = self.deadline.filter(|_| mine) else {
                    return reject("you can use your time bank on your turn");
                };
                if self.time_bank.is_some() {
                    return reject("your time bank is already running");
                }
                if p.time_bank_ms == 0 {
                    return reject("your time bank is empty");
                }
                let add = p.time_bank_ms;
                self.players[i].time_bank_ms = 0;
                self.deadline = Some(deadline + add);
                self.time_bank = Some((client_id.to_string(), add));
                // The same state, with more time: actions sent meanwhile still count.
                self.updates(now)
            }
            (Command::Leave, Some(i)) => {
                self.players[i].connected = false;
                self.remove_player(i);
                self.changed(now)
            }
            (Command::RunTwice { yes }, Some(i)) => {
                let seat = self.players[i].seat;
                if !self.answer_runs(seat, yes) {
                    return reject("there's nothing to choose");
                }
                self.changed(now)
            }
            (Command::RequestChips { amount }, Some(i)) => {
                let Some((min, most)) = self.request_limits() else {
                    return reject("this table has no chip requests");
                };
                let p = &self.players[i];
                if amount > 0 {
                    let stack = self.table.stack(p.seat) + p.approved;
                    if self.check_request(stack, amount).is_err() {
                        let reason = if stack >= most {
                            format!("you already have the most allowed ({most} chips)")
                        } else {
                            format!(
                                "ask for {} to {} chips",
                                min.saturating_sub(stack).max(1),
                                most - stack
                            )
                        };
                        return reject(&reason);
                    }
                }
                self.players[i].requested = amount;
                self.changed(now)
            }
        }
    }

    /// The host removes whoever sits in `seat`: they fold out of a hand in
    /// progress and the seat is free from the next hand. They get no more
    /// updates (they can join again).
    pub fn remove(&mut self, seat: usize, now: u64) -> Vec<Outgoing> {
        let Some(i) = self.players.iter().position(|p| p.seat == seat) else {
            return Vec::new();
        };
        self.players[i].connected = false;
        self.remove_player(i);
        self.changed(now)
    }

    /// Gives player `i`'s seat back: now between hands, or once this hand is
    /// over (folding at their turn meanwhile).
    fn remove_player(&mut self, i: usize) {
        let p = &mut self.players[i];
        p.leaving = true;
        let seat = p.seat;
        if self.table.in_hand() && !p.pending {
            self.table.seat_mut(seat).away = true;
        } else {
            self.release_seat(i);
        }
    }

    /// A player's connection dropped: their seat checks or folds until they
    /// come back.
    pub fn disconnected(&mut self, client_id: &str, now: u64) -> Vec<Outgoing> {
        let clock = self.clock(now);
        let Some(p) = self.players.iter_mut().find(|p| p.client_id == client_id) else {
            return Vec::new();
        };
        p.connected = false;
        p.out_since.get_or_insert(clock);
        let seat = p.seat;
        if !p.pending {
            self.table.seat_mut(seat).away = true;
        }
        // Gone at showdown in a hidden hand: they can't show, so they can't win.
        self.forfeit_absent();
        self.changed(now)
    }

    /// How long a person may sit out (by choice, timed out or disconnected)
    /// before their seat is given up, in milliseconds; 0 for no limit.
    /// Checked by [`Self::tick`].
    pub fn set_sit_out_limit(&mut self, ms: u64) {
        self.sit_out_limit_ms = ms;
    }

    /// Whether `client_id` owes the table hands (a club's call time): while
    /// they do, sitting out or being away doesn't take them out of hands.
    /// They're dealt in, post their blinds and check or fold, and neither
    /// the sit-out limit nor missed hands remove them. When it ends, someone
    /// still out starts the sit-out limit over from `now`. Returns whether
    /// they're at the table.
    pub fn set_must_play(&mut self, client_id: &str, on: bool, now: u64) -> bool {
        let clock = self.clock(now);
        let Some(p) = self.players.iter_mut().find(|p| p.client_id == client_id) else {
            return false;
        };
        if p.must_play && !on && p.out_since.is_some() {
            p.out_since = Some(clock);
        }
        p.must_play = on;
        true
    }

    /// The host's own answer to running it twice (seat 0).
    pub fn host_run_twice(&mut self, yes: bool, now: u64) -> Result<Vec<Outgoing>, PlayError> {
        if !self.has_host || !self.answer_runs(0, yes) {
            return Err(PlayError::IllegalAction);
        }
        Ok(self.changed(now))
    }

    /// Records `seat`'s answer to running it twice, if the hand is asking it.
    fn answer_runs(&mut self, seat: usize, yes: bool) -> bool {
        let Some(Awaiting::RunChoice(seats)) = self.table.awaiting() else {
            return false;
        };
        if !seats.contains(&seat) || self.run_answers.iter().any(|&(s, _)| s == seat) {
            return false;
        }
        self.run_answers.push((seat, yes));
        true
    }

    /// Settles running it twice once every pot is settled: see
    /// [`Self::pot_runs`]. Otherwise it keeps waiting.
    fn decide_runs(&mut self) {
        if self.is_paused() {
            return;
        }
        if !matches!(self.table.awaiting(), Some(Awaiting::RunChoice(_))) {
            self.run_answers.clear();
            return;
        }
        if let Some(runs) = self.pot_runs(false) {
            let _ = self.table.choose_pot_runs(&runs);
            self.run_answers.clear();
        }
    }

    /// How many times each pot runs, decided pot by pot: twice when every
    /// person who can win it said yes, once as soon as one of them said no
    /// or is away. Bots go along with the people: a pot only bots can win
    /// runs twice only if every person still in said yes, and with no people
    /// left at all the board runs once. `None` while a pot still waits for
    /// an answer; with `timed_out`, an answer not given counts as no.
    fn pot_runs(&self, timed_out: bool) -> Option<Vec<u8>> {
        let Some(Awaiting::RunChoice(seats)) = self.table.awaiting() else {
            return None;
        };
        // Each person's answer: yes, no (away counts as no), or not yet.
        let answer = |s: usize| {
            if self.table.seat(s).away {
                return Some(false);
            }
            let a = self
                .run_answers
                .iter()
                .find(|&&(a, _)| a == s)
                .map(|&(_, y)| y);
            if timed_out { Some(a == Some(true)) } else { a }
        };
        let person = |s: &usize| self.table.seat(*s).human;
        // Every person in the hand, as for a pot only bots can win.
        let everyone: Vec<usize> = seats.into_iter().filter(person).collect();
        let decide = |people: &[usize]| -> Option<u8> {
            if people.is_empty() {
                return Some(1);
            }
            let answers: Vec<Option<bool>> = people.iter().map(|&s| answer(s)).collect();
            if answers.contains(&Some(false)) {
                Some(1)
            } else if answers.iter().all(|&a| a == Some(true)) {
                Some(2)
            } else {
                None
            }
        };
        self.table
            .run_pots()
            .iter()
            .map(|eligible| {
                if eligible.len() < 2 {
                    return Some(1);
                }
                let people: Vec<usize> = eligible.iter().copied().filter(person).collect();
                decide(if people.is_empty() {
                    &everyone
                } else {
                    &people
                })
            })
            .collect()
    }

    /// The host's own action (seat 0).
    pub fn host_act(
        &mut self,
        kind: &str,
        amount: u64,
        now: u64,
    ) -> Result<Vec<Outgoing>, PlayError> {
        // Without a host seat, seat 0 is someone else's.
        if !self.has_host {
            return Err(PlayError::IllegalAction);
        }
        let action = parse_action(kind, amount).ok_or(PlayError::IllegalAction)?;
        self.table.act(0, action)?;
        Ok(self.changed(now))
    }

    /// Lets a bot or an away player act. Returns no updates if it's a
    /// person's turn.
    pub fn advance(&mut self, now: u64) -> Result<Vec<Outgoing>, PlayError> {
        if self.table.advance()? {
            Ok(self.changed(now))
        } else {
            Ok(Vec::new())
        }
    }

    /// Deals the next hand: people who joined take their seats, people who
    /// left give theirs back, people who are away sit out, and someone
    /// disconnected for [`DROP_AFTER_HANDS`] hands is removed. Fails, dealing
    /// nothing, with fewer than two players in.
    pub fn new_hand(&mut self, now: u64) -> Result<Vec<Outgoing>, PlayError> {
        self.deal_next(now, DealWith::Random)
    }

    /// Like [`TableHost::new_hand`], dealt from a provably fair seed the
    /// players and the host agreed ([`ducy_play::fair_deal`]): the hole cards go
    /// to the dealt seats in seat order, so anyone with the seed can check
    /// every card ([`ducy_play::Deal::from_seed`]).
    pub fn new_hand_from_seed(
        &mut self,
        now: u64,
        seed: &[u8; 32],
    ) -> Result<Vec<Outgoing>, PlayError> {
        self.deal_next(now, DealWith::Seed(seed))
    }

    /// Like [`TableHost::new_hand`], with cards the host never sees: a
    /// trustless shuffle (#134) prepared a deck for `players` (client ids),
    /// and only they can be dealt in; anyone else seated sits this hand out.
    /// The hand then waits for the board street by street
    /// ([`TableHost::deal_board`]) and for hands at showdown
    /// ([`TableHost::reveal`]); [`TableHost::awaiting`] says which. Not at a
    /// table with bots, which would need their cards, or with a host seat.
    pub fn new_hand_hidden(
        &mut self,
        now: u64,
        players: &[String],
    ) -> Result<Vec<Outgoing>, PlayError> {
        if self.has_host || (0..self.table.num_seats()).any(|s| self.table.seat(s).bot.is_some()) {
            return Err(PlayError::InvalidSetup);
        }
        self.deal_next(now, DealWith::Hidden(players))
    }

    /// What a hidden hand is waiting for: board cards, or these seats'
    /// hands at showdown.
    pub fn awaiting(&self) -> Option<Awaiting> {
        self.table.awaiting()
    }

    /// The board cards a hidden hand is waiting for, unlocked by the host.
    pub fn deal_board(&mut self, cards: &[Card], now: u64) -> Result<Vec<Outgoing>, PlayError> {
        self.table.deal_board(cards)?;
        Ok(self.changed(now))
    }

    /// At showdown, `seat` showed its hand, checked against the shuffle by
    /// the caller.
    pub fn reveal(
        &mut self,
        seat: usize,
        cards: Deck,
        now: u64,
    ) -> Result<Vec<Outgoing>, PlayError> {
        self.table.reveal(seat, cards)?;
        Ok(self.changed(now))
    }

    /// At showdown, `seat` doesn't show (or its cards didn't check out): it
    /// can't win.
    pub fn forfeit(&mut self, seat: usize, now: u64) -> Result<Vec<Outgoing>, PlayError> {
        self.table.forfeit(seat)?;
        Ok(self.changed(now))
    }

    /// Seats a hidden hand waits on to show, who can't: disconnected or
    /// gone. They forfeit (not while paused: everyone is waited for then).
    fn forfeit_absent(&mut self) {
        if self.is_paused() {
            return;
        }
        let Some(Awaiting::Reveals(seats)) = self.table.awaiting() else {
            return;
        };
        for seat in seats {
            let here = self
                .players
                .iter()
                .any(|p| p.seat == seat && p.connected && !p.leaving);
            if !here {
                let _ = self.table.forfeit(seat);
            }
        }
    }

    fn deal_next(&mut self, now: u64, with: DealWith) -> Result<Vec<Outgoing>, PlayError> {
        if self.table.in_hand() {
            return Err(PlayError::IllegalAction);
        }
        while let Some(i) = self
            .players
            .iter()
            .position(|p| p.leaving || (p.missed >= DROP_AFTER_HANDS && !p.must_play))
        {
            self.release_seat(i);
        }
        self.apply_pending();
        // The stacks the next hand starts with, before any top-ups.
        self.note_biggest();
        // Chips approved during the last hand, up to the table maximum: a
        // player may have won chips since asking. What doesn't fit is handed
        // back (a Refund); the host's own chips come from nowhere, so theirs
        // just aren't added.
        let host_chips = std::mem::take(&mut self.host_approved);
        let (fits, _) = self.fit(0, host_chips);
        if fits > 0 {
            let _ = self.table.add_chips(0, fits);
        }
        for i in 0..self.players.len() {
            let seat = self.players[i].seat;
            // (Someone sitting down gets theirs in take_seat.)
            if !self.players[i].pending {
                let chips = std::mem::take(&mut self.players[i].approved);
                let (fits, over) = self.fit(seat, chips);
                if fits > 0 {
                    let _ = self.table.add_chips(seat, fits);
                }
                if over > 0 {
                    self.refunds.push(Refund {
                        client_id: self.players[i].client_id.clone(),
                        seat,
                        chips: over,
                    });
                }
            }
            if self.players[i].pending {
                self.players[i].pending = false;
                self.take_seat(seat, self.players[i].name.clone());
                if !self.players[i].connected {
                    self.table.seat_mut(seat).away = true;
                }
            }
            // Away (disconnected, or timed out twice): not dealt in. Nor, in
            // a hidden deal, anyone the deck wasn't made for.
            let out = self.table.seat(seat).away || self.players[i].out_by_choice;
            let not_in_deck =
                matches!(with, DealWith::Hidden(ids) if !ids.contains(&self.players[i].client_id));
            if self.players[i].must_play && out && !not_in_deck {
                // Owing the table hands: dealt in anyway, posting their
                // blinds and checking or folding as an away player does.
                self.table.seat_mut(seat).away = true;
                self.table.seat_mut(seat).sitting_out = false;
            } else {
                self.table.seat_mut(seat).sitting_out = out || not_in_deck;
            }
        }
        match with {
            DealWith::Random => self.table.new_hand()?,
            DealWith::Seed(seed) => self.table.new_hand_from_seed(seed)?,
            DealWith::Hidden(_) => self.table.new_hand_hidden()?,
        }
        for p in &mut self.players {
            p.missed = if p.connected { 0 } else { p.missed + 1 };
            // Each hand puts some time back into everyone's time bank.
            p.time_bank_ms = (p.time_bank_ms + TIME_BANK_REFILL_MS).min(TIME_BANK_MS);
        }
        Ok(self.changed(now))
    }

    /// People seated, the host included, and how many of them would be dealt
    /// into the next hand.
    pub fn players_in(&self) -> usize {
        self.table.players_in()
    }

    /// Runs the turn clock: a person out of time checks or folds, and after
    /// two timeouts in a row they're away until they sit back in.
    pub fn tick(&mut self, now: u64) -> Vec<Outgoing> {
        if self.is_paused() {
            return Vec::new();
        }
        let mut out = self.expire_sit_outs(now);
        let Some(deadline) = self.deadline else {
            return out;
        };
        if now < deadline {
            return out;
        }
        // Out of time to choose: whoever hasn't answered says no.
        if let Some(runs) = self.pot_runs(true) {
            let _ = self.table.choose_pot_runs(&runs);
            self.run_answers.clear();
            out.extend(self.changed(now));
            return out;
        }
        // Out of time to show at showdown: whoever hasn't can't win.
        if let Some(Awaiting::Reveals(seats)) = self.table.awaiting() {
            for seat in seats {
                let _ = self.table.forfeit(seat);
            }
            out.extend(self.changed(now));
            return out;
        }
        let Some(seat) = self.table.to_act() else {
            return out;
        };
        if self.table.act_default(seat).is_err() {
            return out;
        }
        if let Some(p) = self.players.iter_mut().find(|p| p.seat == seat) {
            p.timeouts += 1;
            if p.timeouts >= 2 {
                self.table.seat_mut(seat).away = true;
                p.out_since.get_or_insert(now);
            }
        }
        out.extend(self.changed(now));
        out
    }

    /// People out longer than the sit-out limit give their seat up (with
    /// their chips, at a table with a bank); they're told why first.
    fn expire_sit_outs(&mut self, now: u64) -> Vec<Outgoing> {
        if self.sit_out_limit_ms == 0 {
            return Vec::new();
        }
        let limit = self.sit_out_limit_ms;
        let expired: Vec<String> = self
            .players
            .iter()
            .filter(|p| {
                !p.leaving
                    && !p.must_play
                    && p.out_since.is_some_and(|t| now.saturating_sub(t) >= limit)
            })
            .map(|p| p.client_id.clone())
            .collect();
        if expired.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<Outgoing> = expired
            .iter()
            .map(|c| Outgoing {
                to: c.clone(),
                update: Update::Rejected {
                    reason: "sat out too long: your seat was given up".to_string(),
                },
            })
            .collect();
        for c in &expired {
            if let Some(i) = self.players.iter().position(|p| &p.client_id == c) {
                self.remove_player(i);
            }
        }
        out.extend(self.changed(now));
        out
    }

    /// How much of `chips` fits on `seat`'s stack under the maximum (with a
    /// bank; all of it without), and how much is over.
    fn fit(&self, seat: usize, chips: u64) -> (u64, u64) {
        let Some(most) = self.buy_in_max() else {
            return (chips, 0);
        };
        let fits = chips.min(most.saturating_sub(self.table.stack(seat)));
        (fits, chips - fits)
    }

    fn take_seat(&mut self, seat: usize, name: String) {
        let s = self.table.seat_mut(seat);
        s.name = name;
        s.id = format!("player{seat}");
        s.human = true;
        s.away = false;
        s.sitting_out = false;
        // With a bank, people sit down with no chips and ask for some.
        if self.bank.is_some() {
            let _ = self.table.set_stack(seat, 0);
            let i = self.players.iter().position(|p| p.seat == seat);
            if let Some(chips) = i.map(|i| std::mem::take(&mut self.players[i].approved)) {
                let _ = self.table.add_chips(seat, chips);
            }
        } else {
            let _ = self.table.reset_stack(seat);
        }
    }

    fn release_seat(&mut self, i: usize) {
        let p = self.players.remove(i);
        if self.bank.is_some() {
            let stack = if p.pending {
                0
            } else {
                self.table.stack(p.seat)
            };
            self.departed.push(Departure {
                client_id: p.client_id.clone(),
                seat: p.seat,
                chips: stack + p.approved,
            });
        }
        if p.pending {
            return;
        }
        let s = self.table.seat_mut(p.seat);
        if s.bot.is_some() {
            s.name = s.bot_name.clone();
            s.id = self.bot_ids[p.seat].clone();
        } else {
            // Back to an empty seat.
            s.name.clear();
            s.id.clear();
        }
        s.human = false;
        s.away = false;
        s.sitting_out = false;
        // Their chips leave with them.
        if self.bank.is_some() {
            let _ = self.table.set_stack(p.seat, 0);
        } else {
            let _ = self.table.reset_stack(p.seat);
        }
    }

    fn welcome_and_update(&mut self, client_id: &str, seat: usize, now: u64) -> Vec<Outgoing> {
        let mut out = vec![Outgoing {
            to: client_id.to_string(),
            update: Update::Welcome { seat },
        }];
        out.extend(self.changed(now));
        out
    }

    /// Something changed: restart the clock if the turn moved, and send
    /// every connected player their view.
    fn changed(&mut self, now: u64) -> Vec<Outgoing> {
        // Someone who left (or was removed) during a hand is gone once it's
        // over.
        if !self.table.in_hand() {
            while let Some(i) = self.players.iter().position(|p| p.leaving) {
                self.release_seat(i);
            }
            // Settings changed during the hand: from the next one.
            self.apply_pending();
        }
        self.note_biggest();
        // A hidden hand at showdown doesn't wait for anyone who can't show,
        // and running it twice is settled once everyone has chosen.
        self.forfeit_absent();
        self.decide_runs();
        self.seq += 1;
        let turn = self
            .table
            .hand()
            .filter(|h| !h.is_complete())
            .map(|h| (self.table.hand_number(), h.events().len()));
        if turn != self.turn {
            // A time bank that was running: what's left on the clock goes back
            // into it (up to what was added).
            if let Some((who, added)) = self.time_bank.take() {
                let left = self
                    .deadline
                    .map_or(0, |d| d.saturating_sub(self.clock(now)));
                if let Some(p) = self.players.iter_mut().find(|p| p.client_id == who) {
                    p.time_bank_ms = (p.time_bank_ms + left.min(added)).min(TIME_BANK_MS);
                }
            }
            self.turn = turn;
            let person = self.table.to_act().is_some() && !self.table.auto_to_act();
            let clock = self.clock(now);
            self.deadline = (person && self.turn_ms > 0).then(|| clock + self.turn_ms);
            // So is choosing whether to run it twice.
            if matches!(self.table.awaiting(), Some(Awaiting::RunChoice(_))) {
                let ms = if self.turn_ms > 0 {
                    self.turn_ms.min(RUN_CHOICE_MS)
                } else {
                    RUN_CHOICE_MS
                };
                self.deadline = Some(clock + ms);
            }
            // Showing at showdown is on the clock too, even at a table without one.
            if matches!(self.table.awaiting(), Some(Awaiting::Reveals(_))) {
                let ms = if self.turn_ms > 0 {
                    self.turn_ms
                } else {
                    REVEAL_MS
                };
                self.deadline = Some(clock + ms);
            }
        }
        self.updates(now)
    }

    /// Every connected player's current view.
    pub fn updates(&self, now: u64) -> Vec<Outgoing> {
        let turn_ms_left = self.turn_ms_left(now);
        let now = self.clock(now);
        self.players
            .iter()
            .filter(|p| p.connected)
            .map(|p| {
                let mut view = self.table.view(p.seat);
                if p.pending {
                    // The bot still plays this hand; its cards stay hidden.
                    view.seats[0].cards = None;
                    view.legal = None;
                }
                // What they may ask for: the next hand's limits, if new.
                let chips = self.request_limits().map(|(min, max)| ChipsView {
                    min,
                    max,
                    requested: p.requested,
                    approved: p.approved,
                });
                let seat = self.table.seat(p.seat);
                let (missed_small_blind, missed_big_blind) = self.table.missed_blinds(p.seat);
                let me = SeatStatus {
                    sitting_out: p.out_by_choice || seat.away || seat.sitting_out,
                    waiting_for_big_blind: self.table.waiting_for_big_blind(p.seat),
                    missed_small_blind,
                    missed_big_blind,
                    out_ms_left: p
                        .out_since
                        .filter(|_| self.sit_out_limit_ms > 0)
                        .map(|t| self.sit_out_limit_ms.saturating_sub(now.saturating_sub(t))),
                    run_twice: self
                        .run_answers
                        .iter()
                        .find(|&&(s, _)| s == p.seat)
                        .map(|&(_, y)| y),
                    time_bank_ms: p.time_bank_ms,
                    time_bank_on: self
                        .time_bank
                        .as_ref()
                        .is_some_and(|(who, _)| *who == p.client_id),
                };
                Outgoing {
                    to: p.client_id.clone(),
                    update: Update::State {
                        seq: self.seq,
                        view: Box::new(view),
                        turn_ms_left,
                        chips,
                        me: Some(me),
                    },
                }
            })
            .collect()
    }
}

pub(crate) fn parse_action(kind: &str, amount: u64) -> Option<Action> {
    Some(match kind {
        "fold" => Action::Fold,
        "check" => Action::Check,
        "call" => Action::Call,
        "bet" => Action::Bet(amount),
        "raise" => Action::Raise(amount),
        "allin" => Action::AllIn,
        _ => return None,
    })
}
