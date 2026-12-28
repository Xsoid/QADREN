import Foundation

private func check(_ condition: @autoclosure () -> Bool, _ message: String) {
    guard condition() else { fatalError("FAIL: " + message) }
}

@main
struct ScenarioRunResultTests {
    static func main() {
        let last = ScenarioRunState.LastRun(
            id: "run", trigger: "schedule", state: "completed", error: nil,
            batch_id: nil, created_at: 1, finished_at: 2, objects: nil,
            not_executed: 42
        )
        let snapshot = ScenarioWidgetSnapshot(
            run: ScenarioRunState(active: nil, last: last, skipped: [])
        )
        let result = ScenarioRunResult.evaluate(snapshot)
        check(result?.note == "Не выполнено: 42", "deferred plan items are visible without a file batch")
        check(result?.noteTone == .paused, "deferred plan items use the paused attention tone")
        let progressJSON = #"{"run_id":"run","stage":"archive","category":"archive","index":0,"total":0,"bytes":0,"archive":{"stage":"files","completed":25,"total":100}}"#
        let progress = try! JSONDecoder().decode(WorkerDatabaseProgress.self, from: Data(progressJSON.utf8))
        check(progress.archive?.fraction == 0.25, "archive bytes produce measured stage progress")
        let scanning = WorkerArchiveProgress(stage: "scan", completed: 42, total: nil)
        check(scanning.fraction == nil, "scan without a total is indeterminate")
        check(WorkerArchiveProgress(stage: "files", completed: 200, total: 100).fraction == 1, "progress cannot exceed 100 percent")
        check(WorkerArchiveProgress(stage: "files", completed: 0, total: 0).fraction == nil, "empty byte totals do not fake a finished run")
        let active = ScenarioRunState.Run(id: "run", trigger: "manual", state: "planning", waiting_reason: nil, created_at: 1, waiting_for_scenario: nil)
        var working = ScenarioWidgetSnapshot(run: ScenarioRunState(active: active, last: nil, skipped: []))
        working.databaseProgress = progress
        check(ScenarioStage.evaluate(working).headline == "Файлы архива", "archive stage reaches the widget")
        check(ScenarioStage.evaluate(working).detail.contains("этому этапу"), "percentage scope is explicit")
        check(scanning.detail.contains("42"), "scan reports discovered objects without a fake percentage")
        print("Scenario run result native tests passed")
    }
}
