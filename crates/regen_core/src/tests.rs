use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;

use crate::{
    Access, BoxError, Graph, GraphError, Hooks, NoHooks, Outcome, Resource, StageCx, StageErrorKind, StageEvent,
    StageId, StageSpec, StageStatus,
};

use StageId::*;

#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl Log {
    fn push(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }
    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl Hooks<Log> for Log {
    fn event(&self, _: &Log, event: &StageEvent) {
        match event {
            StageEvent::Started { id } => self.push(format!("start {id}")),
            StageEvent::Finished { id, status, .. } => self.push(format!("end {id} {status:?}")),
        }
    }
}

fn done(_: &StageCx<'_, Log>) -> Result<Outcome, BoxError> {
    Ok(Outcome::Done)
}

fn exclusive(id: StageId) -> StageSpec {
    StageSpec::new(id).uses(Resource::Workers, Access::Write)
}

#[test]
fn conflicting_stages_run_in_declaration_order_on_the_caller_thread() {
    let caller = std::thread::current().id();
    let log = Log::default();
    let mut graph = Graph::new();
    for id in [RecordTrack, AssetTrack, FinalizePluginRecords] {
        graph
            .add(exclusive(id), move |cx: &StageCx<'_, Log>| {
                assert_eq!(std::thread::current().id(), caller);
                cx.ctx.push(format!("run {}", cx.id()));
                Ok(Outcome::Done)
            })
            .unwrap();
    }
    let report = graph.run(&log, &log).unwrap();
    assert_eq!(
        log.lines(),
        [
            "start Record Track",
            "run Record Track",
            "end Record Track Done",
            "start Asset Track",
            "run Asset Track",
            "end Asset Track Done",
            "start Finalize Plugin Records",
            "run Finalize Plugin Records",
            "end Finalize Plugin Records Done",
        ]
    );
    assert!(report.stages.iter().all(|(_, status, _)| *status == StageStatus::Done));
}

/// AnimText reads only the finalized plugin, so it starts while Previs (which holds the pool) runs.
#[test]
fn a_stage_starts_once_its_inputs_are_ready_without_waiting_for_unrelated_ones() {
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let log = Log::default();
    let mut graph = Graph::new();
    graph.add(exclusive(FinalizePluginRecords), done).unwrap();
    graph
        .add(exclusive(GeneratePrevis).reads(&[FinalizePluginRecords]), move |cx: &StageCx<'_, Log>| {
            let overlapped = started_rx.recv_timeout(Duration::from_secs(10)).is_ok();
            cx.ctx.push(format!("previs saw anim text start: {overlapped}"));
            Ok(Outcome::Done)
        })
        .unwrap();
    graph
        .add(StageSpec::new(GenerateAnimText).reads(&[FinalizePluginRecords]), move |_: &StageCx<'_, Log>| {
            started_tx.send(()).unwrap();
            Ok(Outcome::Done)
        })
        .unwrap();
    graph.add(exclusive(PackBa2).reads(&[GeneratePrevis, GenerateAnimText]), done).unwrap();
    graph.run(&log, &NoHooks).unwrap();
    assert_eq!(log.lines(), ["previs saw anim text start: true"]);
}

#[test]
fn products_flow_along_declared_inputs() {
    let log = Log::default();
    let mut graph = Graph::new();
    graph
        .add(StageSpec::new(RecordTrack), |cx: &StageCx<'_, Log>| {
            cx.publish(41u32);
            Ok(Outcome::Done)
        })
        .unwrap();
    graph.add(StageSpec::new(AssetTrack), |_: &StageCx<'_, Log>| Ok(Outcome::Skipped)).unwrap();
    graph
        .add(StageSpec::new(FinalizePluginRecords).reads(&[RecordTrack, AssetTrack]), |cx: &StageCx<'_, Log>| {
            let value = cx.input::<u32>(RecordTrack)?.unwrap();
            cx.ctx.push(format!("read {value}"));
            assert!(cx.input::<u32>(AssetTrack)?.is_none(), "a skipped stage has no product");
            assert!(matches!(cx.input::<String>(RecordTrack), Err(StageErrorKind::ProductType(RecordTrack, _))));
            cx.publish(*value + 1);
            Ok(Outcome::Done)
        })
        .unwrap();
    graph
        .add(StageSpec::new(GenerateLod).reads(&[FinalizePluginRecords]), |cx: &StageCx<'_, Log>| {
            let value = cx.take::<u32>(FinalizePluginRecords)?.unwrap();
            cx.ctx.push(format!("took {value}"));
            assert!(cx.take::<u32>(FinalizePluginRecords)?.is_none(), "taken once");
            Ok(Outcome::Done)
        })
        .unwrap();
    let report = graph.run(&log, &NoHooks).unwrap();
    assert_eq!(log.lines(), ["read 41", "took 42"]);
    assert_eq!(report.stages[1].1, StageStatus::Skipped);
}

#[test]
fn reading_an_undeclared_input_fails_the_stage() {
    let mut graph = Graph::new();
    graph.add(StageSpec::new(RecordTrack), done).unwrap();
    graph
        .add(StageSpec::new(AssetTrack), |cx: &StageCx<'_, Log>| {
            cx.input::<u32>(RecordTrack)?;
            Ok(Outcome::Done)
        })
        .unwrap();
    let error = graph.run(&Log::default(), &NoHooks).unwrap_err();
    assert_eq!(error.stage, AssetTrack);
    assert!(matches!(error.kind, StageErrorKind::UndeclaredInput(RecordTrack)));
    assert_eq!(error.to_string(), "Asset Track: reads Record Track without declaring it as an input");
}

#[derive(Debug, thiserror::Error)]
#[error("disk full")]
struct DiskFull;

#[test]
fn the_first_failure_stops_later_stages_and_keeps_the_body_error() {
    let log = Log::default();
    let mut graph = Graph::new();
    graph.add(exclusive(RecordTrack), |_: &StageCx<'_, Log>| Err(DiskFull.into())).unwrap();
    graph.add(exclusive(AssetTrack), |_: &StageCx<'_, Log>| panic!("must not start")).unwrap();
    let error = graph.run(&log, &log).unwrap_err();
    assert_eq!(error.stage, RecordTrack);
    assert_eq!(error.to_string(), "Record Track: disk full");
    assert!(error.downcast::<DiskFull>().is_ok());
    assert_eq!(log.lines(), ["start Record Track", "end Record Track Failed"]);
}

#[test]
fn inputs_must_be_added_first_and_ids_are_unique() {
    let mut graph: Graph<'_, Log> = Graph::new();
    assert_eq!(
        graph.add(StageSpec::new(AssetTrack).reads(&[RecordTrack]), done).err(),
        Some(GraphError::UnknownInput { stage: AssetTrack, input: RecordTrack })
    );
    graph.add(StageSpec::new(RecordTrack), done).unwrap();
    assert_eq!(graph.add(StageSpec::new(RecordTrack), done).err(), Some(GraphError::Duplicate(RecordTrack)));
    assert_eq!(graph.ids(), [RecordTrack]);
}

#[test]
fn readers_share_a_resource_and_a_writer_waits() {
    let (tx, rx) = mpsc::channel::<StageId>();
    let rx = Mutex::new(rx);
    let mut graph = Graph::new();
    let read = |id| StageSpec::new(id).uses(Resource::PluginFile, Access::Read);
    let tx_a = tx.clone();
    graph
        .add(read(GenerateAnimText), move |_: &StageCx<'_, Log>| {
            tx_a.send(GenerateAnimText).unwrap();
            Ok(Outcome::Done)
        })
        .unwrap();
    let rx_ref = &rx;
    graph
        .add(read(GenerateLod), move |_: &StageCx<'_, Log>| {
            // Both readers run together: the other one's start arrives while this one runs.
            let other = rx_ref.lock().unwrap().recv_timeout(Duration::from_secs(10));
            assert_eq!(other, Ok(GenerateAnimText));
            Ok(Outcome::Done)
        })
        .unwrap();
    graph
        .add(StageSpec::new(GeneratePrevis).uses(Resource::PluginFile, Access::Write), move |_: &StageCx<'_, Log>| {
            tx.send(GeneratePrevis).unwrap();
            Ok(Outcome::Done)
        })
        .unwrap();
    let report = graph.run(&Log::default(), &NoHooks).unwrap();
    assert!(report.stages.iter().all(|(_, status, _)| *status == StageStatus::Done));
    assert_eq!(rx.lock().unwrap().try_recv(), Ok(GeneratePrevis), "the writer ran after both readers");
}

#[test]
#[should_panic(expected = "stage blew up")]
fn a_panic_in_a_concurrent_stage_propagates_without_hanging() {
    let mut graph = Graph::new();
    graph
        .add(StageSpec::new(RecordTrack), |_: &StageCx<'_, Log>| -> Result<Outcome, BoxError> { panic!("stage blew up") })
        .unwrap();
    graph.add(StageSpec::new(AssetTrack), done).unwrap();
    let _ = graph.run(&Log::default(), &NoHooks);
}

#[test]
fn concurrent_failures_report_the_stage_added_first() {
    let (tx, rx) = mpsc::channel::<()>();
    let mut graph = Graph::new();
    graph
        .add(StageSpec::new(RecordTrack), move |_: &StageCx<'_, Log>| -> Result<Outcome, BoxError> {
            // Fails only after the later stage has already failed.
            let _ = rx.recv_timeout(Duration::from_secs(10));
            Err("record failed".into())
        })
        .unwrap();
    graph
        .add(StageSpec::new(AssetTrack), move |_: &StageCx<'_, Log>| -> Result<Outcome, BoxError> {
            let error = Err("asset failed".into());
            tx.send(()).unwrap();
            error
        })
        .unwrap();
    let error = graph.run(&Log::default(), &NoHooks).unwrap_err();
    assert_eq!(error.to_string(), "Record Track: record failed");
}

#[test]
fn hooks_wrap_each_stage_between_its_events() {
    struct Wrap(Mutex<Vec<String>>);
    impl Hooks<Log> for Wrap {
        fn event(&self, _: &Log, event: &StageEvent) {
            self.0.lock().unwrap().push(format!("{event:?}").split_whitespace().next().unwrap().to_string());
        }
        fn around(&self, _: &Log, id: StageId, run: &mut dyn FnMut() -> StageStatus) -> StageStatus {
            self.0.lock().unwrap().push(format!("enter {id}"));
            let status = run();
            self.0.lock().unwrap().push(format!("leave {id} {status:?}"));
            status
        }
    }
    let wrap = Wrap(Mutex::new(Vec::new()));
    let mut graph = Graph::new();
    graph.add(StageSpec::new(PackBa2), done).unwrap();
    graph.run(&Log::default(), &wrap).unwrap();
    assert_eq!(*wrap.0.lock().unwrap(), ["Started", "enter Pack BA2", "leave Pack BA2 Done", "Finished"]);
}
