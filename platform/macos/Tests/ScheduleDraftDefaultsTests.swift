import Foundation

private func check(_ condition: @autoclosure () -> Bool, _ message: String) {
    guard condition() else { fatalError("FAIL: " + message) }
}

@main
struct ScheduleDraftDefaultsTests {
    static func main() {
        check(
            ScheduleDraft.initialDaysMask == 0,
            "a new weekly schedule starts with no selected days"
        )
        print("Schedule draft default tests passed")
    }
}
