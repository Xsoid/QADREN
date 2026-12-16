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
        print("Scenario run result native tests passed")
    }
}
