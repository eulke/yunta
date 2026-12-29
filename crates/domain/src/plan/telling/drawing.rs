//! The drawing of a plan with every place in it worked out, so no screen measures anything.

use super::super::card::{
    AmountChange, BranchView, LaneGapView, LaneView, Painted, PieceLook, PieceView, ScreenCaseView,
    ScreenItemView, ScreenView, Share, StageEnd, StageFlow, StagePlace, StagePlaceIs, StageView,
    StageWay, Tick, TreeAction, TreeResultView, UndoLook,
};
use super::super::figures::money;
use super::super::picture::{
    Amounts, Drawing, Fork, Lanes, Piece, PieceState, Screen, Stage, StageBack, Stages, Tree,
};
use super::super::Amount;
use super::{route, texts, Teller};

impl Teller<'_> {
    pub(super) fn paint(&self, drawing: &Drawing) -> Painted {
        match drawing {
            Drawing::Words(words) => Painted::Words {
                was: words.was.clone(),
                now: words.now.clone(),
            },
            Drawing::Screens(screens) => Painted::Screens {
                heads: self.sides(),
                today: screens.today.as_ref().map(|screen| self.screen(screen)),
                after: (screens.after.iter())
                    .map(|case| ScreenCaseView {
                        when: case.when.clone(),
                        screen: self.screen(&case.screen),
                    })
                    .collect(),
                choose: (screens.after.len() > 1).then(|| "See it when".to_owned()),
            },
            Drawing::Parts(parts) => Painted::Parts {
                parts: self.pieces(&parts.parts),
            },
            Drawing::Stages(stages) => self.stages(stages),
            Drawing::Lanes(lanes) => self.lanes(lanes),
            Drawing::Calendar(_) => Painted::Calendar(self.steps()),
            Drawing::Route(it) => Painted::Route(route::draw(it)),
            Drawing::Amounts(amounts) => self.amounts(amounts),
            Drawing::Tree(tree) => self.tree(tree),
            Drawing::Fork(fork) => self.fork(fork),
            Drawing::Image(image) => Painted::Image {
                svg: image.svg.clone(),
                says: image.says.clone(),
            },
        }
    }

    /// The names of the two sides of a drawing that compares.
    fn sides(&self) -> Vec<String> {
        let [_, today, after] = self.outcome_heads();
        texts([today, after])
    }

    pub(super) fn pieces(&self, pieces: &[Piece]) -> Vec<PieceView> {
        let pieces = pieces.iter().map(|piece| {
            let (is, says) = match piece.is {
                PieceState::New => (PieceLook::New, "new"),
                PieceState::Changes => (PieceLook::Changes, "changes"),
                PieceState::AsToday => (PieceLook::AsToday, "as today"),
            };
            PieceView {
                name: piece.name.clone(),
                is,
                says: says.to_owned(),
                does: piece.does.clone(),
                steps: self.refs(&piece.steps),
            }
        });
        pieces.collect()
    }

    fn screen(&self, screen: &Screen) -> ScreenView {
        let items = screen.items.iter().map(|item| ScreenItemView {
            is: item.is,
            says: item.says.clone(),
            step: item.step.as_ref().and_then(|step| self.step_ref(step)),
        });
        ScreenView {
            name: screen.name.clone(),
            items: items.collect(),
        }
    }

    fn stages(&self, drawing: &Stages) -> Painted {
        let mut flows: Vec<String> = Vec::new();
        for flow in drawing.stages.iter().flat_map(|stage| &stage.flows) {
            if !flows.contains(&flow.does) {
                flows.push(flow.does.clone());
            }
        }
        let end = |name: &str| {
            let at = drawing.places.iter().position(|place| place == name);
            at.and_then(|at| u32::try_from(at).ok())
                .map_or(StageEnd::User, |at| StageEnd::Place { at })
        };
        let flow = |does: &str| {
            let at = flows.iter().position(|flow| flow == does);
            at.and_then(|at| u32::try_from(at).ok()).unwrap_or_default()
        };
        let uses = |stage: &Stage, place: &str| {
            let mut flows = stage.flows.iter();
            flows.any(|flow| flow.from == place || flow.to == place)
        };
        let stages = drawing.stages.iter().enumerate().map(|(at, stage)| {
            let places = drawing.places.iter().map(|place| {
                let before = drawing.stages.get(..at).unwrap_or_default();
                StagePlace {
                    name: place.clone(),
                    is: match () {
                        () if uses(stage, place) => StagePlaceIs::Used,
                        () if before.iter().any(|before| uses(before, place)) => StagePlaceIs::Idle,
                        () => StagePlaceIs::Absent,
                    },
                }
            });
            StageView {
                name: stage.name.clone(),
                says: stage.says.clone(),
                steps: self.refs(&stage.steps),
                places: places.collect(),
                flows: (stage.flows.iter())
                    .map(|it| StageFlow {
                        from: end(&it.from),
                        to: end(&it.to),
                        flow: flow(&it.does),
                    })
                    .collect(),
                way_back: way_back(&drawing.stages, at),
            }
        });
        Painted::Stages {
            user: drawing.user.clone(),
            stages: stages.collect(),
            flows,
        }
    }

    fn lanes(&self, drawing: &Lanes) -> Painted {
        let at = |moment: u64| Share::of(moment, drawing.end);
        let lanes = drawing.lanes.iter().map(|lane| LaneView {
            name: lane.name.clone(),
            says: lane.says.clone(),
            after: lane.after,
            steps: self.refs(&lane.steps),
            end: at(lane.at.iter().copied().max().unwrap_or(0)),
            at: lane.at.iter().copied().map(at).collect(),
            gap: lane.gap.as_ref().map(|gap| LaneGapView {
                from: at(gap.from),
                to: at(gap.to),
                says: gap.says.clone(),
            }),
        });
        Painted::Lanes {
            ticks: (drawing.ticks.iter())
                .map(|tick| Tick {
                    at: at(tick.at),
                    label: tick.label.clone(),
                })
                .collect(),
            lanes: lanes.collect(),
        }
    }

    fn amounts(&self, drawing: &Amounts) -> Painted {
        let rows = &drawing.rows;
        let both = rows.iter().flat_map(|row| [row.today, row.after]);
        let largest = both.map(size).max().unwrap_or(0);
        let bar = |amount: Amount| Share::of(size(amount), largest);
        let say = |amount: Amount| money(&drawing.sign, amount);
        let sum = |amounts: Vec<Amount>| Amount::sum(amounts).map_or_else(String::new, say);
        Painted::Amounts {
            heads: self.sides(),
            rows: (rows.iter())
                .map(|row| AmountChange {
                    what: row.what.clone(),
                    steps: self.refs(&row.steps),
                    today: say(row.today),
                    after: say(row.after),
                    today_bar: bar(row.today),
                    after_bar: bar(row.after),
                })
                .collect(),
            total: AmountChange {
                what: drawing.total.clone(),
                steps: Vec::new(),
                today: sum(rows.iter().map(|row| row.today).collect()),
                after: sum(rows.iter().map(|row| row.after).collect()),
                today_bar: Share::default(),
                after_bar: Share::default(),
            },
        }
    }

    fn tree(&self, drawing: &Tree) -> Painted {
        let builder = self.builder();
        let results = drawing.results.iter().map(|result| {
            let actions = self.refs(&result.steps).into_iter().map(|step| {
                let known = self.of.plan.step(&step.id);
                TreeAction {
                    what: known.map_or_else(String::new, |step| step.title.clone()),
                    who: (known.and_then(|step| step.who.clone()))
                        .unwrap_or_else(|| builder.to_owned()),
                    step,
                }
            });
            TreeResultView {
                what: result.what.clone(),
                measure: result.measure.clone(),
                actions: actions.collect(),
            }
        });
        Painted::Tree {
            goal: drawing.goal.clone(),
            today: drawing.today.clone(),
            results: results.collect(),
        }
    }

    fn fork(&self, drawing: &Fork) -> Painted {
        let branches = drawing.branches.iter().map(|branch| BranchView {
            answer: branch.answer.clone(),
            then: branch.then.clone(),
            odd: branch.odd,
        });
        Painted::Fork {
            question: drawing.question.clone(),
            step: drawing.step.as_ref().and_then(|step| self.step_ref(step)),
            branches: branches.collect(),
        }
    }

    /// Who builds the steps nobody else does.
    pub(super) fn builder(&self) -> &str {
        let builder = self.of.ahead.and_then(|ahead| ahead.builder.as_deref());
        builder.unwrap_or("an agent")
    }
}

/// The way back under the moment `at`: said by the first of those in a row that share it.
fn way_back(stages: &[Stage], at: usize) -> Option<StageWay> {
    let here = stages.get(at)?.way_back.as_ref()?;
    let same = |stage: &&Stage| stage.way_back.as_ref() == Some(here);
    let said = at.checked_sub(1).and_then(|before| stages.get(before));
    let covers = match said.filter(same) {
        Some(_) => 0,
        None => stages.iter().skip(at).take_while(same).count(),
    };
    let (says, undo) = match here {
        StageBack::Open(says) => (says, UndoLook::Free),
        StageBack::Closed(says) => (says, UndoLook::Never),
    };
    Some(StageWay {
        says: says.clone(),
        undo,
        covers: u32::try_from(covers).unwrap_or_default(),
    })
}

fn size(amount: Amount) -> u64 {
    amount.hundredths().unsigned_abs()
}
