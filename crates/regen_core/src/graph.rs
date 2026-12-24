//! A stage declares the stages whose products it reads (`inputs`) and the shared things it touches (`resources`). The
//! scheduler starts a stage once every input has finished and none of its resources is held in a conflicting way by a
//! running stage; among the startable stages the one added first wins, so a graph whose stages all conflict runs in
//! declaration order. A stage that is the only one startable while nothing runs executes on the caller's thread;
//! otherwise stages run on scoped threads. A failure stops new starts; running stages finish, and the error of the
//! failed stage added first is returned, so concurrent failures report deterministically.

use std::any::Any;
use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::error::{BoxError, GraphError, StageError, StageErrorKind};
use crate::event::{StageEvent, StageStatus};
use crate::StageId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Resource {
    TargetPlugin,
    PluginFile,
    /// The whole worker pool: a stage that sizes its own work to every core.
    Workers,
    Sink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

#[derive(Clone, Debug)]
pub struct StageSpec {
    pub id: StageId,
    pub inputs: Vec<StageId>,
    pub resources: Vec<(Resource, Access)>,
}

impl StageSpec {
    pub fn new(id: StageId) -> Self {
        Self { id, inputs: Vec::new(), resources: Vec::new() }
    }

    pub fn reads(mut self, inputs: &[StageId]) -> Self {
        self.inputs.extend_from_slice(inputs);
        self
    }

    pub fn uses(mut self, resource: Resource, access: Access) -> Self {
        self.resources.push((resource, access));
        self
    }

    fn conflicts(&self, other: &StageSpec) -> bool {
        self.resources.iter().any(|(resource, access)| {
            other.resources.iter().any(|(theirs, their_access)| {
                resource == theirs && (*access == Access::Write || *their_access == Access::Write)
            })
        })
    }
}

/// Whether a stage did its work. A skipped stage publishes nothing; its dependents still run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Skipped,
}

/// Closures `FnOnce(&StageCx<C>) -> Result<Outcome, BoxError>` are stages.
pub trait Stage<C: ?Sized + Sync>: Send {
    fn run(self: Box<Self>, cx: &StageCx<'_, C>) -> Result<Outcome, BoxError>;
}

impl<C, F> Stage<C> for F
where
    C: ?Sized + Sync,
    F: FnOnce(&StageCx<'_, C>) -> Result<Outcome, BoxError> + Send,
{
    fn run(self: Box<Self>, cx: &StageCx<'_, C>) -> Result<Outcome, BoxError> {
        (*self)(cx)
    }
}

type Product = Arc<dyn Any + Send + Sync>;

pub struct StageCx<'r, C: ?Sized> {
    id: StageId,
    inputs: &'r [StageId],
    products: &'r Mutex<HashMap<StageId, Product>>,
    pub ctx: &'r C,
}

impl<C: ?Sized> StageCx<'_, C> {
    pub fn id(&self) -> StageId {
        self.id
    }

    fn check_input(&self, id: StageId) -> Result<(), StageErrorKind> {
        if self.inputs.contains(&id) { Ok(()) } else { Err(StageErrorKind::UndeclaredInput(id)) }
    }

    /// The product `id` published; `None` when it was skipped or published nothing.
    pub fn input<T: Any + Send + Sync>(&self, id: StageId) -> Result<Option<Arc<T>>, StageErrorKind> {
        self.check_input(id)?;
        let product = self.products.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned();
        product
            .map(|product| product.downcast::<T>().map_err(|_| StageErrorKind::ProductType(id, std::any::type_name::<T>())))
            .transpose()
    }

    /// Moves `id`'s product out: its last reader takes it, so it is dropped when this stage is done with it.
    pub fn take<T: Any + Send + Sync>(&self, id: StageId) -> Result<Option<T>, StageErrorKind> {
        self.check_input(id)?;
        let mut products = self.products.lock().unwrap_or_else(|e| e.into_inner());
        let Some(product) = products.remove(&id) else { return Ok(None) };
        let typed = product.downcast::<T>().map_err(|_| StageErrorKind::ProductType(id, std::any::type_name::<T>()))?;
        match Arc::try_unwrap(typed) {
            Ok(value) => Ok(Some(value)),
            Err(shared) => {
                products.insert(id, shared);
                Err(StageErrorKind::ProductShared(id))
            }
        }
    }

    /// Sets this stage's product; a second publish replaces the first.
    pub fn publish<T: Any + Send + Sync>(&self, value: T) {
        self.products.lock().unwrap_or_else(|e| e.into_inner()).insert(self.id, Arc::new(value));
    }
}

/// The scheduler's callbacks, made on the stage's own thread.
pub trait Hooks<C: ?Sized>: Sync {
    fn event(&self, _ctx: &C, _event: &StageEvent) {}

    /// Wraps one stage's run, between its `Started` and `Finished` events; it must call `run` once.
    /// Taps keep their per-stage state on this frame.
    fn around(&self, _ctx: &C, _id: StageId, run: &mut dyn FnMut() -> StageStatus) -> StageStatus {
        run()
    }
}

pub struct NoHooks;

impl<C: ?Sized> Hooks<C> for NoHooks {}

type BoxedStage<'a, C> = Box<dyn Stage<C> + 'a>;

struct Node<'a, C: ?Sized + Sync> {
    spec: StageSpec,
    stage: Box<dyn Stage<C> + 'a>,
}

/// Stages in declaration order, which is always a topological order.
pub struct Graph<'a, C: ?Sized + Sync> {
    nodes: Vec<Node<'a, C>>,
}

impl<C: ?Sized + Sync> Default for Graph<'_, C> {
    fn default() -> Self {
        Self { nodes: Vec::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunReport {
    pub stages: Vec<(StageId, StageStatus, Duration)>,
}

enum State {
    Waiting,
    Running,
    Finished(StageStatus),
}

type Finished = (usize, Result<Outcome, BoxError>, Duration);

/// Sends the stage's result, or `None` when its thread unwinds before it could.
struct ReportOnDrop(Option<mpsc::Sender<Option<Finished>>>);

impl ReportOnDrop {
    fn send(mut self, finished: Finished) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(Some(finished));
        }
    }
}

impl Drop for ReportOnDrop {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(None);
        }
    }
}

impl<'a, C: ?Sized + Sync> Graph<'a, C> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, spec: StageSpec, stage: impl Stage<C> + 'a) -> Result<&mut Self, GraphError> {
        if self.position(spec.id).is_some() {
            return Err(GraphError::Duplicate(spec.id));
        }
        if let Some(input) = spec.inputs.iter().copied().find(|input| self.position(*input).is_none()) {
            return Err(GraphError::UnknownInput { stage: spec.id, input });
        }
        self.nodes.push(Node { spec, stage: Box::new(stage) });
        Ok(self)
    }

    pub fn ids(&self) -> Vec<StageId> {
        self.nodes.iter().map(|node| node.spec.id).collect()
    }

    fn position(&self, id: StageId) -> Option<usize> {
        self.nodes.iter().position(|node| node.spec.id == id)
    }

    pub fn run(self, ctx: &C, hooks: &dyn Hooks<C>) -> Result<RunReport, StageError> {
        let (specs, mut stages): (Vec<StageSpec>, Vec<Option<BoxedStage<'a, C>>>) =
            self.nodes.into_iter().map(|node| (node.spec, Some(node.stage))).unzip();
        let products = Mutex::new(HashMap::new());
        let mut states: Vec<State> = specs.iter().map(|_| State::Waiting).collect();
        let mut elapsed = vec![Duration::ZERO; specs.len()];
        let mut failure: Option<(usize, StageError)> = None;

        let execute = |index: usize, stage: Box<dyn Stage<C> + 'a>| -> (usize, Result<Outcome, BoxError>, Duration) {
            let spec = &specs[index];
            hooks.event(ctx, &StageEvent::Started { id: spec.id });
            let started = Instant::now();
            let cx = StageCx { id: spec.id, inputs: &spec.inputs, products: &products, ctx };
            let mut stage = Some(stage);
            let mut result = None;
            let status = hooks.around(ctx, spec.id, &mut || {
                let ran = stage.take().expect("Hooks::around runs a stage once").run(&cx);
                let status = match &ran {
                    Ok(Outcome::Done) => StageStatus::Done,
                    Ok(Outcome::Skipped) => StageStatus::Skipped,
                    Err(_) => StageStatus::Failed,
                };
                result = Some(ran);
                status
            });
            let result = result.expect("Hooks::around must run the stage");
            let took = started.elapsed();
            hooks.event(ctx, &StageEvent::Finished { id: spec.id, status, elapsed: took });
            (index, result, took)
        };

        let mut settle = |states: &mut [State], (index, result, took): Finished| {
            elapsed[index] = took;
            states[index] = State::Finished(match result {
                Ok(Outcome::Done) => StageStatus::Done,
                Ok(Outcome::Skipped) => StageStatus::Skipped,
                Err(error) => {
                    if failure.as_ref().is_none_or(|(first, _)| index < *first) {
                        failure = Some((index, StageError::wrap(specs[index].id, error)));
                    }
                    StageStatus::Failed
                }
            });
        };

        std::thread::scope(|scope| {
            let (done_tx, done_rx) = mpsc::channel::<Option<Finished>>();
            let mut running = 0usize;
            // A panicking stage stops new starts; its panic is re-raised once the others end.
            let mut panicked = false;
            let mut handles = Vec::new();
            loop {
                let mut startable: Vec<usize> = Vec::new();
                let stopped = panicked || states.iter().any(|s| matches!(s, State::Finished(StageStatus::Failed)));
                if !stopped {
                    for index in 0..specs.len() {
                        let ready = matches!(states[index], State::Waiting)
                            && specs[index].inputs.iter().all(|input| {
                                let at = specs.iter().position(|s| s.id == *input).expect("inputs are validated on add");
                                matches!(states[at], State::Finished(_))
                            });
                        let free = (0..specs.len())
                            .filter(|other| matches!(states[*other], State::Running) || startable.contains(other))
                            .all(|other| !specs[index].conflicts(&specs[other]));
                        if ready && free {
                            startable.push(index);
                        }
                    }
                }
                if running == 0 && startable.len() == 1 {
                    let index = startable[0];
                    states[index] = State::Running;
                    let stage = stages[index].take().expect("a stage runs once");
                    settle(&mut states, execute(index, stage));
                    continue;
                }
                for index in startable {
                    states[index] = State::Running;
                    let stage = stages[index].take().expect("a stage runs once");
                    let report = ReportOnDrop(Some(done_tx.clone()));
                    let execute = &execute;
                    running += 1;
                    handles.push(scope.spawn(move || report.send(execute(index, stage))));
                }
                if running == 0 {
                    break;
                }
                let finished = done_rx.recv().expect("the loop holds a sender");
                running -= 1;
                match finished {
                    Some(finished) => settle(&mut states, finished),
                    None => panicked = true,
                }
            }
            for handle in handles {
                if let Err(payload) = handle.join() {
                    std::panic::resume_unwind(payload);
                }
            }
        });

        if let Some((_, error)) = failure {
            return Err(error);
        }
        let stages = specs
            .iter()
            .zip(states)
            .zip(elapsed)
            .map(|((spec, state), took)| {
                let status = match state {
                    State::Finished(status) => status,
                    State::Waiting | State::Running => StageStatus::NotRun,
                };
                (spec.id, status, took)
            })
            .collect();
        Ok(RunReport { stages })
    }
}
