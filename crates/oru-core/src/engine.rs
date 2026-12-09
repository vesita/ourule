//! M1/M2 内核：Match 状态、Family 分派、回合游标、纯函数 step、事件流、只读投影。

use std::collections::BTreeMap;
use std::sync::Arc;

use oru_lang::ast::{
    BinaryOp, Effect, EffectKind, Expr, ExprKind, Outcome as AstOutcome, Path, PathRoot, Per,
    UnaryOp, Visibility as AstVisibility,
};
use serde::Serialize;

use crate::definition::{BoardDefinition, Definition, DefinitionError, FamilyDefinition};
use crate::event::{Event, EventKind, ResourceScope, Visibility};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum OutcomeKind {
    Win,
    Lose,
    Draw,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutcomeRecord {
    pub kind: OutcomeKind,
    pub winner: Option<usize>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionOffer {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<ActionTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionTarget {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActorSeat {
    seat: usize,
    turn: u32,
    active: usize,
    authority: Arc<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Perspective {
    Admin,
    Spectator,
    Seat(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RuleError {
    GameOver,
    UnknownAction(String),
    NotAllowed { action: String, reason: String },
    Eval(String),
    BadSeats(String),
    Definition(DefinitionError),
}

impl std::fmt::Display for RuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GameOver => f.write_str("对局已经结束"),
            Self::UnknownAction(action) => write!(f, "没有动作「{action}」"),
            Self::NotAllowed { action, reason } => {
                write!(f, "动作「{action}」现在不能做：{reason}")
            }
            Self::Eval(message) => write!(f, "规则表达式错误：{message}"),
            Self::BadSeats(message) => write!(f, "座位数非法：{message}"),
            Self::Definition(error) => write!(f, "规则定义错误：{error}"),
        }
    }
}

impl std::error::Error for RuleError {}

#[derive(Debug, Clone)]
pub struct Match {
    definition: Arc<Definition>,
    family: FamilyState,
    seats: usize,
    active: usize,
    turn: u32,
    taken: u32,
    outcome: Option<OutcomeRecord>,
    rng: u64,
    events: Vec<Event>,
    authority: Arc<()>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FamilyState {
    Duel(DuelState),
    Board(BoardState),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardView {
    pub rows: usize,
    pub cols: usize,
    pub cells: Vec<Option<usize>>,
    pub line_length: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardState {
    pub cells: Vec<Option<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuelState {
    pub resources: BTreeMap<String, ResourceValues>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceValues {
    Player(Vec<i64>),
    Game(i64),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceView {
    pub per: String,
    pub visibility: String,
    pub values: Vec<Option<i64>>,
    pub min: Option<i64>,
    pub max: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadModel {
    pub title: String,
    pub seats: usize,
    pub active: usize,
    pub turn: u32,
    pub taken: u32,
    pub finished: bool,
    pub outcome: Option<OutcomeRecord>,
    pub offers: Vec<ActionOffer>,
    pub resources: BTreeMap<String, ResourceView>,
    pub board: Option<BoardView>,
    pub events: Vec<Event>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub events: Vec<Event>,
    pub model: ReadModel,
}

impl Match {
    pub fn start(
        definition: Definition,
        seats: Option<usize>,
        seed: u64,
    ) -> Result<Self, RuleError> {
        let seats = seats.unwrap_or(definition.seats);
        if !(2..=8).contains(&seats) {
            return Err(RuleError::BadSeats(format!("必须是 2–8，拿到 {seats}")));
        }
        let family = match definition.family() {
            FamilyDefinition::Duel(duel) => {
                let mut resources = BTreeMap::new();
                for (name, resource) in &duel.resources {
                    let values = match resource.per {
                        Per::Player => ResourceValues::Player(
                            (0..seats).map(|_| clamp(resource, resource.init)).collect(),
                        ),
                        Per::Game => ResourceValues::Game(clamp(resource, resource.init)),
                        Per::Team => {
                            return Err(RuleError::Definition(DefinitionError(
                                "当前运行时不支持 per team 资源".to_string(),
                            )));
                        }
                    };
                    resources.insert(name.clone(), values);
                }
                FamilyState::Duel(DuelState { resources })
            }
            FamilyDefinition::Board(board) => FamilyState::Board(BoardState {
                cells: vec![None; board.rows.saturating_mul(board.cols)],
            }),
        };
        let mut game = Self {
            definition: Arc::new(definition),
            family,
            seats,
            active: 0,
            turn: 1,
            taken: 0,
            outcome: None,
            rng: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
            events: Vec::new(),
            authority: Arc::new(()),
        };
        game.push_event(Visibility::Public, EventKind::MatchStarted { seats });
        let start_effects = game
            .duel_definition()
            .map(|duel| duel.trigger("start").to_vec())
            .unwrap_or_default();
        game.apply_effects(&start_effects, None, None)?;
        if game.outcome.is_none() {
            game.push_event(
                Visibility::Public,
                EventKind::TurnStarted {
                    seat: game.active,
                    turn: game.turn,
                },
            );
            let turn_start = game
                .duel_definition()
                .map(|duel| duel.trigger("turnStart").to_vec())
                .unwrap_or_default();
            game.apply_effects(&turn_start, None, None)?;
        }
        Ok(game)
    }

    pub fn definition(&self) -> &Definition {
        self.definition.as_ref()
    }

    pub fn seats(&self) -> usize {
        self.seats
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn turn(&self) -> u32 {
        self.turn
    }

    pub fn taken(&self) -> u32 {
        self.taken
    }

    pub fn outcome(&self) -> Option<&OutcomeRecord> {
        self.outcome.as_ref()
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn actor(&self, seat: usize) -> Result<ActorSeat, RuleError> {
        if seat >= self.seats {
            return Err(RuleError::BadSeats(format!(
                "行动者座位 {seat} 超出本局 {} 个座位",
                self.seats
            )));
        }
        if seat != self.active {
            return Err(RuleError::NotAllowed {
                action: "act-as".to_string(),
                reason: format!("当前轮到座位 {}，不能由座位 {seat} 行动", self.active),
            });
        }
        Ok(ActorSeat {
            seat,
            turn: self.turn,
            active: self.active,
            authority: self.authority.clone(),
        })
    }

    pub fn offers(&self) -> Result<Vec<ActionOffer>, RuleError> {
        self.offers_for(Perspective::Admin)
    }

    pub fn offers_for(&self, perspective: Perspective) -> Result<Vec<ActionOffer>, RuleError> {
        if self.outcome.is_some() {
            return Ok(Vec::new());
        }
        let mut offers = Vec::new();
        if let FamilyState::Board(board_state) = &self.family {
            let FamilyDefinition::Board(board) = self.definition.family() else {
                return Err(RuleError::Eval(
                    "Match family 与 Definition 不匹配".to_string(),
                ));
            };
            return Ok(board_offers(board, board_state, self.active));
        }
        let duel = self
            .duel_definition()
            .ok_or_else(|| RuleError::Eval("Duel family state mismatch".to_string()))?;
        for action in &duel.actions {
            if let Some(when) = &action.when
                && !expr_visible(when, duel, self.active, self.seats, perspective)
            {
                continue;
            }
            let allowed = match &action.when {
                None => true,
                Some(when) => self.eval(when)?.as_bool()?,
            };
            if allowed {
                offers.push(ActionOffer {
                    id: action.id.clone(),
                    label: action.label.clone(),
                    target: None,
                });
            }
        }
        Ok(offers)
    }

    /// 推进一帧：一帧只处理一个动作；失败时原 Match 完全不变。
    pub fn step(
        &mut self,
        actor: ActorSeat,
        action_id: &str,
        target: Option<&str>,
        perspective: Perspective,
    ) -> Result<Step, RuleError> {
        if !Arc::ptr_eq(&actor.authority, &self.authority)
            || actor.seat != self.active
            || actor.active != self.active
            || actor.turn != self.turn
        {
            return Err(RuleError::NotAllowed {
                action: action_id.to_string(),
                reason: format!("ActorSeat 不属于本局或已过期；当前座位 {}", self.active),
            });
        }
        if let Some(duel) = self.duel_definition()
            && let Some(action) = duel.action(action_id)
            && let Some(condition) = &action.when
            && !expr_visible(condition, duel, self.active, self.seats, perspective)
        {
            return Err(RuleError::NotAllowed {
                action: action_id.to_string(),
                reason: "依赖私有资源的动作只能由座位视角执行".to_string(),
            });
        }
        let mut next = self.clone();
        let start = next.events.len();
        next.step_inner(action_id, target)?;
        let model = next.read(perspective)?;
        let events = next.events[start..]
            .iter()
            .filter(|event| event_visible(event.visibility, perspective))
            .cloned()
            .collect();
        *self = next;
        Ok(Step { events, model })
    }

    fn step_inner(&mut self, action_id: &str, target: Option<&str>) -> Result<(), RuleError> {
        if self.outcome.is_some() {
            return Err(RuleError::GameOver);
        }
        if matches!(self.family, FamilyState::Board(_)) {
            return self.step_board(action_id, target);
        }
        let action = self
            .duel_definition()
            .and_then(|duel| duel.action(action_id))
            .cloned()
            .ok_or_else(|| RuleError::UnknownAction(action_id.to_string()))?;
        if let Some(when) = &action.when
            && !self.eval(when)?.as_bool()?
        {
            return Err(RuleError::NotAllowed {
                action: action_id.to_string(),
                reason: "when 条件不满足".to_string(),
            });
        }
        if target.is_some() {
            return Err(RuleError::NotAllowed {
                action: action_id.to_string(),
                reason: "duel 动作不接受 target".to_string(),
            });
        }

        let actor = self.active;
        self.taken = self.taken.saturating_add(1);
        self.push_event(
            Visibility::Public,
            EventKind::ActionResolved {
                seat: actor,
                action: action.id.clone(),
                label: action.label.clone(),
            },
        );
        self.apply_effects(&action.effects, Some(actor), Some(&action.label))?;

        if self.outcome.is_none() {
            self.check_wins(actor)?;
        }
        if self.outcome.is_none() {
            let turn_end = self
                .duel_definition()
                .map(|duel| duel.trigger("turnEnd").to_vec())
                .unwrap_or_default();
            self.apply_effects(&turn_end, Some(actor), Some(&action.label))?;
        }
        self.complete_action(actor)
    }

    pub fn read(&self, perspective: Perspective) -> Result<ReadModel, RuleError> {
        if let Perspective::Seat(seat) = perspective
            && seat >= self.seats
        {
            return Err(RuleError::BadSeats(format!(
                "视角座位 {seat} 超出本局 {} 个座位",
                self.seats
            )));
        }
        let resources = self
            .duel_state()
            .into_iter()
            .flat_map(|state| state.resources.iter())
            .filter_map(|(name, _)| {
                self.duel_definition()
                    .and_then(|duel| duel.resource(name))
                    .map(|resource| (name, resource))
            })
            .map(|(name, resource)| {
                let values = match self
                    .duel_state()
                    .and_then(|state| state.resources.get(name))
                {
                    Some(ResourceValues::Player(values)) => values
                        .iter()
                        .enumerate()
                        .map(|(seat, value)| {
                            if resource_visible_for(
                                resource,
                                &Path {
                                    root: PathRoot::SelfSeat,
                                    name: name.clone(),
                                    span: oru_lang::span::Span::empty(0),
                                },
                                seat,
                                self.seats,
                                perspective,
                            ) {
                                Some(*value)
                            } else {
                                None
                            }
                        })
                        .collect(),
                    Some(ResourceValues::Game(value)) => {
                        vec![if resource_visible_for(
                            resource,
                            &Path {
                                root: PathRoot::Game,
                                name: name.clone(),
                                span: oru_lang::span::Span::empty(0),
                            },
                            self.active,
                            self.seats,
                            perspective,
                        ) {
                            Some(*value)
                        } else {
                            None
                        }]
                    }
                    None => Vec::new(),
                };
                (
                    name.clone(),
                    ResourceView {
                        per: match resource.per {
                            Per::Player => "player",
                            Per::Game => "game",
                            Per::Team => "team",
                        }
                        .to_string(),
                        visibility: match resource.visibility {
                            AstVisibility::Public => "public",
                            AstVisibility::Private => "private",
                        }
                        .to_string(),
                        values,
                        min: resource.min,
                        max: resource.max,
                    },
                )
            })
            .collect();
        let board = match (&self.family, self.definition.family()) {
            (FamilyState::Board(state), FamilyDefinition::Board(def)) => Some(BoardView {
                rows: def.rows,
                cols: def.cols,
                cells: state.cells.clone(),
                line_length: def.line_length,
            }),
            _ => None,
        };
        Ok(ReadModel {
            title: self.definition.title.clone(),
            seats: self.seats,
            active: self.active,
            turn: self.turn,
            taken: self.taken,
            finished: self.outcome.is_some(),
            outcome: self.outcome.clone(),
            offers: self.offers_for(perspective)?,
            resources,
            board,
            events: self
                .events
                .iter()
                .filter(|event| event_visible(event.visibility, perspective))
                .cloned()
                .collect(),
        })
    }

    fn apply_effects(
        &mut self,
        effects: &[Effect],
        actor: Option<usize>,
        action: Option<&str>,
    ) -> Result<(), RuleError> {
        for effect in effects {
            match &effect.kind {
                EffectKind::Set { path, value } => {
                    let value = self.eval(value)?.as_int()?;
                    self.write_path(path, value)?;
                }
                EffectKind::Add { path, value } => {
                    let delta = self.eval(value)?.as_int()?;
                    let previous = self.read_path(path)?;
                    let next = self.clamp_path(path, previous.saturating_add(delta))?;
                    self.write_path(path, next)?;
                }
                EffectKind::Sub { path, value } => {
                    let delta = self.eval(value)?.as_int()?;
                    let previous = self.read_path(path)?;
                    let next = self.clamp_path(path, previous.saturating_sub(delta))?;
                    self.write_path(path, next)?;
                }
                EffectKind::Say { text } => {
                    let text = self.interpolate(text, actor, action);
                    self.push_event(Visibility::Public, EventKind::Said { text });
                }
                EffectKind::End { outcome, text } => {
                    let outcome = match outcome {
                        AstOutcome::Win => OutcomeKind::Win,
                        AstOutcome::Lose => OutcomeKind::Lose,
                        AstOutcome::Draw => OutcomeKind::Draw,
                    };
                    let winner = match outcome {
                        OutcomeKind::Win => Some(self.active),
                        OutcomeKind::Lose => Some((self.active + 1) % self.seats),
                        OutcomeKind::Draw => None,
                    };
                    let text = text
                        .as_deref()
                        .map(|template| self.interpolate(template, actor, action))
                        .unwrap_or_else(|| default_outcome_text(&outcome, winner));
                    self.finish(outcome, winner, text);
                    break;
                }
            }
            if self.outcome.is_some() && !matches!(effect.kind, EffectKind::End { .. }) {
                // 结束效果之后的同批效果不再执行，避免在已结束对局上继续改状态。
                break;
            }
        }
        Ok(())
    }

    fn step_board(&mut self, action_id: &str, target: Option<&str>) -> Result<(), RuleError> {
        if action_id != "place" {
            return Err(RuleError::UnknownAction(action_id.to_string()));
        }
        let target = target.ok_or_else(|| RuleError::NotAllowed {
            action: action_id.to_string(),
            reason: "place 需要 target 格位，例如 a1".to_string(),
        })?;
        let FamilyDefinition::Board(def) = self.definition.family() else {
            return Err(RuleError::Eval(
                "board state 与 Definition 不匹配".to_string(),
            ));
        };
        let index = parse_cell(target, def).ok_or_else(|| RuleError::NotAllowed {
            action: action_id.to_string(),
            reason: format!("target `{target}` 不是合法格位"),
        })?;
        let actor = self.active;
        let won = {
            let FamilyState::Board(board) = &mut self.family else {
                return Err(RuleError::Eval("board state 与 Match 不匹配".to_string()));
            };
            if board.cells.get(index).is_none_or(Option::is_some) {
                return Err(RuleError::NotAllowed {
                    action: action_id.to_string(),
                    reason: format!("格位 {target} 已被占用"),
                });
            }
            board.cells[index] = Some(actor);
            board_winner(board, def, actor)
        };
        self.taken = self.taken.saturating_add(1);
        let label = format!("落子 {target}");
        self.push_event(
            Visibility::Public,
            EventKind::ActionResolved {
                seat: actor,
                action: action_id.to_string(),
                label,
            },
        );
        self.push_event(
            Visibility::Public,
            EventKind::PiecePlaced {
                seat: actor,
                target: target.to_string(),
            },
        );
        if won {
            self.finish(
                OutcomeKind::Win,
                Some(actor),
                format!("玩家{} 连成一线获胜", actor + 1),
            );
        }
        self.complete_action(actor)
    }

    /// Family 结算完成后统一收尾：记录回合结束、检查上限/Family 终止条件、推进游标。
    fn complete_action(&mut self, actor: usize) -> Result<(), RuleError> {
        self.push_event(Visibility::Public, EventKind::TurnEnded { seat: actor });
        if self.outcome.is_some() {
            return Ok(());
        }
        let limit = self
            .definition
            .max_turns
            .saturating_mul(u32::try_from(self.seats).unwrap_or(u32::MAX));
        if self.taken >= limit {
            self.finish(OutcomeKind::Draw, None, "回合数用尽，平局".to_string());
        } else if matches!(self.family, FamilyState::Board(_)) && board_full(&self.family) {
            self.finish(OutcomeKind::Draw, None, "棋盘已满，平局".to_string());
        } else {
            self.advance_turn();
            self.push_event(
                Visibility::Public,
                EventKind::TurnStarted {
                    seat: self.active,
                    turn: self.turn,
                },
            );
            let turn_start = self
                .duel_definition()
                .map(|duel| duel.trigger("turnStart").to_vec())
                .unwrap_or_default();
            self.apply_effects(&turn_start, None, None)?;
        }
        Ok(())
    }

    fn check_wins(&mut self, actor: usize) -> Result<(), RuleError> {
        let Some(duel) = self.duel_definition() else {
            return Ok(());
        };
        for win in &duel.wins {
            if !self.eval(&win.when)?.as_bool()? {
                continue;
            }
            let text = win
                .say
                .as_deref()
                .map(|template| self.interpolate(template, Some(actor), None))
                .unwrap_or_else(|| format!("玩家{} 获胜", actor + 1));
            self.finish(OutcomeKind::Win, Some(actor), text);
            return Ok(());
        }
        Ok(())
    }

    fn finish(&mut self, kind: OutcomeKind, winner: Option<usize>, text: String) {
        self.outcome = Some(OutcomeRecord {
            kind: kind.clone(),
            winner,
            text: text.clone(),
        });
        let outcome = match kind {
            OutcomeKind::Win => "win",
            OutcomeKind::Lose => "lose",
            OutcomeKind::Draw => "draw",
        };
        self.push_event(
            Visibility::Public,
            EventKind::MatchEnded {
                outcome: outcome.to_string(),
                winner,
                text,
            },
        );
    }

    fn advance_turn(&mut self) {
        self.active = (self.active + 1) % self.seats.max(1);
        if self.active == 0 {
            self.turn = self.turn.saturating_add(1);
        }
    }

    fn push_event(&mut self, visibility: Visibility, kind: EventKind) {
        let seq = self.events.len() as u64 + 1;
        self.events.push(Event {
            seq,
            turn: self.turn,
            active: self.active,
            visibility,
            kind,
        });
    }

    fn interpolate(&self, template: &str, actor: Option<usize>, action: Option<&str>) -> String {
        let mut text = template.to_string();
        text = text.replace("{title}", &self.definition.title);
        text = text.replace("{turn}", &self.turn.to_string());
        text = text.replace("{active}", &(self.active + 1).to_string());
        if let Some(actor) = actor {
            text = text.replace("{actor}", &format!("玩家{}", actor + 1));
        }
        if let Some(action) = action {
            text = text.replace("{action}", action);
        }
        text
    }

    fn duel_definition(&self) -> Option<&crate::definition::DuelDefinition> {
        match (self.definition.family(), &self.family) {
            (FamilyDefinition::Duel(duel), FamilyState::Duel(_)) => Some(duel),
            _ => None,
        }
    }

    fn duel_state(&self) -> Option<&DuelState> {
        match &self.family {
            FamilyState::Duel(state) => Some(state),
            FamilyState::Board(_) => None,
        }
    }

    fn duel_state_mut(&mut self) -> Option<&mut DuelState> {
        match &mut self.family {
            FamilyState::Duel(state) => Some(state),
            FamilyState::Board(_) => None,
        }
    }

    fn read_path(&self, path: &Path) -> Result<i64, RuleError> {
        match path.root {
            PathRoot::SelfSeat => self.player_value(self.active, &path.name),
            PathRoot::Other => self.player_value((self.active + 1) % self.seats, &path.name),
            PathRoot::Game => match self
                .duel_state()
                .and_then(|state| state.resources.get(&path.name))
            {
                Some(ResourceValues::Game(value)) => Ok(*value),
                _ => Err(RuleError::Eval(format!("game 资源 `{}` 不存在", path.name))),
            },
        }
    }

    fn player_value(&self, seat: usize, name: &str) -> Result<i64, RuleError> {
        match self
            .duel_state()
            .and_then(|state| state.resources.get(name))
        {
            Some(ResourceValues::Player(values)) => values
                .get(seat)
                .copied()
                .ok_or_else(|| RuleError::Eval(format!("玩家资源 `{name}` 没有座位 {seat}"))),
            _ => Err(RuleError::Eval(format!("玩家资源 `{name}` 不存在"))),
        }
    }

    fn write_path(&mut self, path: &Path, value: i64) -> Result<(), RuleError> {
        let (scope, name) = self.resolve_path(path)?;
        let previous = self.read_path(path)?;
        let resource = self
            .duel_definition()
            .and_then(|duel| duel.resource(&name))
            .ok_or_else(|| RuleError::Eval(format!("资源 `{name}` 不存在")))?;
        let visibility = match (resource.visibility, path.root, resource.per) {
            (AstVisibility::Public, _, _) => Visibility::Public,
            (AstVisibility::Private, PathRoot::SelfSeat, Per::Player) => {
                Visibility::Private(self.active)
            }
            (AstVisibility::Private, PathRoot::Other, Per::Player) => {
                Visibility::Private((self.active + 1) % self.seats)
            }
            (AstVisibility::Private, PathRoot::Game, Per::Game) => Visibility::Private(usize::MAX),
            _ => return Err(RuleError::Eval("资源路径与作用域不匹配".to_string())),
        };
        let next = clamp(resource, value);
        let target_seat = match scope {
            PathRoot::SelfSeat => Some(self.active),
            PathRoot::Other => Some((self.active + 1) % self.seats),
            PathRoot::Game => None,
        };
        match (
            scope,
            self.duel_state_mut()
                .and_then(|state| state.resources.get_mut(&name)),
        ) {
            (PathRoot::Game, Some(ResourceValues::Game(value))) => *value = next,
            (PathRoot::SelfSeat | PathRoot::Other, Some(ResourceValues::Player(values))) => {
                let Some(seat) = target_seat else {
                    return Err(RuleError::Eval("玩家资源缺少座位".to_string()));
                };
                let Some(slot) = values.get_mut(seat) else {
                    return Err(RuleError::Eval("座位越界".to_string()));
                };
                *slot = next;
            }
            _ => return Err(RuleError::Eval(format!("资源 `{name}` 作用域不匹配"))),
        }
        if previous != next {
            let scope = match path.root {
                PathRoot::Game => ResourceScope::Game,
                PathRoot::SelfSeat => ResourceScope::Player(self.active),
                PathRoot::Other => ResourceScope::Player((self.active + 1) % self.seats),
            };
            self.push_event(
                visibility,
                EventKind::ResourceChanged {
                    scope,
                    name,
                    from: previous,
                    to: next,
                },
            );
        }
        Ok(())
    }

    fn clamp_path(&self, path: &Path, value: i64) -> Result<i64, RuleError> {
        let resource = self
            .duel_definition()
            .and_then(|duel| duel.resource(&path.name))
            .ok_or_else(|| RuleError::Eval(format!("资源 `{}` 不存在", path.name)))?;
        Ok(clamp(resource, value))
    }

    fn resolve_path(&self, path: &Path) -> Result<(PathRoot, String), RuleError> {
        Ok((path.root, path.name.clone()))
    }

    fn eval(&self, expr: &Expr) -> Result<Value, RuleError> {
        match &expr.kind {
            ExprKind::Int(value) => Ok(Value::Int(*value)),
            ExprKind::Bool(value) => Ok(Value::Bool(*value)),
            ExprKind::Path(path) => Ok(Value::Int(self.read_path(path)?)),
            ExprKind::Unary { op, expr } => {
                let value = self.eval(expr)?;
                match op {
                    UnaryOp::Not => Ok(Value::Bool(!value.as_bool()?)),
                    UnaryOp::Neg => value
                        .as_int()?
                        .checked_neg()
                        .map(Value::Int)
                        .ok_or_else(|| RuleError::Eval("整数取负溢出".to_string())),
                }
            }
            ExprKind::Binary { op, left, right } => {
                if *op == BinaryOp::And {
                    let left = self.eval(left)?.as_bool()?;
                    return if left {
                        Ok(Value::Bool(self.eval(right)?.as_bool()?))
                    } else {
                        Ok(Value::Bool(false))
                    };
                }
                if *op == BinaryOp::Or {
                    let left = self.eval(left)?.as_bool()?;
                    return if left {
                        Ok(Value::Bool(true))
                    } else {
                        Ok(Value::Bool(self.eval(right)?.as_bool()?))
                    };
                }
                let left = self.eval(left)?;
                let right = self.eval(right)?;
                match op {
                    BinaryOp::Add => Ok(Value::Int(left.as_int()?.saturating_add(right.as_int()?))),
                    BinaryOp::Sub => Ok(Value::Int(left.as_int()?.saturating_sub(right.as_int()?))),
                    BinaryOp::Mul => Ok(Value::Int(left.as_int()?.saturating_mul(right.as_int()?))),
                    BinaryOp::Div => {
                        let dividend = left.as_int()?;
                        let divisor = right.as_int()?;
                        dividend
                            .checked_div(divisor)
                            .map(Value::Int)
                            .ok_or_else(|| {
                                if divisor == 0 {
                                    RuleError::Eval("除以零".to_string())
                                } else {
                                    RuleError::Eval("整数除法溢出".to_string())
                                }
                            })
                    }
                    BinaryOp::Eq => Ok(Value::Bool(left == right)),
                    BinaryOp::Ne => Ok(Value::Bool(left != right)),
                    BinaryOp::Lt => Ok(Value::Bool(left.as_int()? < right.as_int()?)),
                    BinaryOp::Le => Ok(Value::Bool(left.as_int()? <= right.as_int()?)),
                    BinaryOp::Gt => Ok(Value::Bool(left.as_int()? > right.as_int()?)),
                    BinaryOp::Ge => Ok(Value::Bool(left.as_int()? >= right.as_int()?)),
                    BinaryOp::And | BinaryOp::Or => {
                        unreachable!("short-circuit operators returned above")
                    }
                }
            }
        }
    }

    /// 保留给后续 family 的随机效果；当前规则语言尚未暴露 roll。
    #[allow(dead_code)]
    fn next_rand(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }
}

fn board_offers(def: &BoardDefinition, state: &BoardState, _active: usize) -> Vec<ActionOffer> {
    let mut offers = Vec::new();
    for (index, cell) in state.cells.iter().enumerate() {
        if cell.is_none() {
            let target = cell_name(index, def.cols);
            offers.push(ActionOffer {
                id: "place".to_string(),
                label: format!("落子 {target}"),
                target: Some(ActionTarget {
                    id: target.clone(),
                    label: target,
                }),
            });
        }
    }
    offers
}

fn cell_name(index: usize, cols: usize) -> String {
    let row = index / cols;
    let col = index % cols;
    let letter = char::from(b'a' + u8::try_from(col).unwrap_or(0));
    format!("{letter}{}", row + 1)
}

fn parse_cell(target: &str, def: &BoardDefinition) -> Option<usize> {
    let mut chars = target.chars();
    let col_char = chars.next()?;
    if !col_char.is_ascii_lowercase() {
        return None;
    }
    let row = chars.as_str().parse::<usize>().ok()?.checked_sub(1)?;
    let col = usize::try_from(u32::from(col_char) - u32::from('a')).ok()?;
    if row >= def.rows || col >= def.cols {
        return None;
    }
    Some(row * def.cols + col)
}

fn board_full(state: &FamilyState) -> bool {
    match state {
        FamilyState::Board(board) => board.cells.iter().all(Option::is_some),
        FamilyState::Duel(_) => false,
    }
}

fn board_winner(state: &BoardState, def: &BoardDefinition, seat: usize) -> bool {
    let n = def.line_length;
    if n == 0 || n > def.rows.max(def.cols) {
        return false;
    }
    let directions = [(0isize, 1isize), (1, 0), (1, 1), (1, -1)];
    for row in 0..def.rows {
        for col in 0..def.cols {
            for (dr, dc) in directions {
                let end_row = row as isize + dr * (n as isize - 1);
                let end_col = col as isize + dc * (n as isize - 1);
                if end_row < 0
                    || end_col < 0
                    || end_row >= def.rows as isize
                    || end_col >= def.cols as isize
                {
                    continue;
                }
                if (0..n).all(|offset| {
                    let r = (row as isize + dr * offset as isize) as usize;
                    let c = (col as isize + dc * offset as isize) as usize;
                    state.cells[r * def.cols + c] == Some(seat)
                }) {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Value {
    Int(i64),
    Bool(bool),
}

impl Value {
    fn as_int(self) -> Result<i64, RuleError> {
        match self {
            Self::Int(value) => Ok(value),
            Self::Bool(_) => Err(RuleError::Eval("这里需要数字，拿到布尔".to_string())),
        }
    }

    fn as_bool(self) -> Result<bool, RuleError> {
        match self {
            Self::Bool(value) => Ok(value),
            Self::Int(_) => Err(RuleError::Eval("这里需要布尔，拿到数字".to_string())),
        }
    }
}

fn resource_visible_for(
    resource: &crate::definition::ResourceDef,
    path: &Path,
    active: usize,
    seats: usize,
    perspective: Perspective,
) -> bool {
    if resource.visibility == AstVisibility::Public {
        return true;
    }
    let owner = match (path.root, resource.per) {
        (PathRoot::Game, Per::Game) => None,
        (PathRoot::SelfSeat, Per::Player) => Some(active),
        (PathRoot::Other, Per::Player) => Some((active + 1) % seats),
        _ => None,
    };
    match (owner, perspective) {
        (_, Perspective::Admin) => true,
        (Some(owner), Perspective::Seat(viewer)) => owner == viewer,
        _ => false,
    }
}

fn expr_visible(
    expr: &Expr,
    duel: &crate::definition::DuelDefinition,
    active: usize,
    seats: usize,
    perspective: Perspective,
) -> bool {
    match &expr.kind {
        ExprKind::Int(_) | ExprKind::Bool(_) => true,
        ExprKind::Path(path) => {
            let Some(resource) = duel.resource(&path.name) else {
                return false;
            };
            resource_visible_for(resource, path, active, seats, perspective)
        }
        ExprKind::Unary { expr, .. } => expr_visible(expr, duel, active, seats, perspective),
        ExprKind::Binary { left, right, .. } => {
            expr_visible(left, duel, active, seats, perspective)
                && expr_visible(right, duel, active, seats, perspective)
        }
    }
}

fn clamp(resource: &crate::definition::ResourceDef, value: i64) -> i64 {
    let mut value = value;
    if let Some(min) = resource.min {
        value = value.max(min);
    }
    if let Some(max) = resource.max {
        value = value.min(max);
    }
    value
}

fn event_visible(visibility: Visibility, perspective: Perspective) -> bool {
    match (visibility, perspective) {
        (Visibility::Public, _) | (Visibility::Private(_), Perspective::Admin) => true,
        (Visibility::Private(_), Perspective::Spectator) => false,
        (Visibility::Private(owner), Perspective::Seat(viewer)) => owner == viewer,
    }
}

fn default_outcome_text(outcome: &OutcomeKind, winner: Option<usize>) -> String {
    match (outcome, winner) {
        (OutcomeKind::Win, Some(seat)) | (OutcomeKind::Lose, Some(seat)) => {
            format!("玩家{} 获胜", seat + 1)
        }
        (OutcomeKind::Draw, _) => "平局".to_string(),
        _ => "对局结束".to_string(),
    }
}
