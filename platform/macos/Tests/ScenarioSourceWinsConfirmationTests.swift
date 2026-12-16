import Foundation

private func check(_ condition: @autoclosure () -> Bool, _ message: String) {
    guard condition() else { fatalError("FAIL: " + message) }
}

private func scenario(
    direction: String = "left_to_right",
    destinationID: String = "destination",
    destinationRoot: String = "/archive",
    selection: [String] = ["Documents"]
) -> ScenarioEntry {
    ScenarioEntry(
        id: "scenario", name: "Backup",
        left_connection_id: "source", left_root: "/source",
        right_connection_id: destinationID, right_root: destinationRoot,
        direction: direction, enabled: true, revision: 1,
        selected_paths: selection
    )
}

@main
struct ScenarioSourceWinsConfirmationTests {
    static func main() {
        check(
            ScenarioSourceWinsConfirmation.required(
                existing: nil, confirmed: false,
                leftID: "source", leftRoot: "/source",
                rightID: "destination", rightRoot: "/archive",
                direction: "left_to_right", selectedPaths: ["Documents"]
            ),
            "a new one-way Scenario must confirm the source-wins rule"
        )
        check(
            ScenarioSourceWinsConfirmation.required(
                existing: scenario(), confirmed: false,
                leftID: "source", leftRoot: "/source",
                rightID: "destination", rightRoot: "/archive",
                direction: "left_to_right", selectedPaths: ["Documents"]
            ),
            "an existing unconfirmed Scenario must offer the missing confirmation"
        )
        check(
            !ScenarioSourceWinsConfirmation.required(
                existing: scenario(), confirmed: true,
                leftID: "source", leftRoot: "/source",
                rightID: "destination", rightRoot: "/archive",
                direction: "left_to_right", selectedPaths: ["Documents"]
            ),
            "an unchanged confirmed Scenario must not ask again"
        )
        check(
            ScenarioSourceWinsConfirmation.required(
                existing: scenario(), confirmed: true,
                leftID: "source", leftRoot: "/source",
                rightID: "destination", rightRoot: "/new-archive",
                direction: "left_to_right", selectedPaths: ["Documents"]
            ),
            "a changed destination must ask again"
        )
        check(
            ScenarioSourceWinsConfirmation.required(
                existing: scenario(), confirmed: true,
                leftID: "source", leftRoot: "/source",
                rightID: "destination", rightRoot: "/archive",
                direction: "left_to_right", selectedPaths: ["Documents", "Photos"]
            ),
            "a changed selection must ask again"
        )
        check(
            !ScenarioSourceWinsConfirmation.required(
                existing: scenario(), confirmed: false,
                leftID: "source", leftRoot: "/source",
                rightID: "destination", rightRoot: "/archive",
                direction: "bidirectional", selectedPaths: ["Documents"]
            ),
            "a two-way Scenario uses conflict decisions instead"
        )
        print("Scenario source-wins confirmation native tests passed")
    }
}
