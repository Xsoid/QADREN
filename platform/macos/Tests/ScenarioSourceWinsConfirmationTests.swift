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
    static func main() throws {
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
        let source = try StorageRegistryBridge.addISPmanager(name: "Archive fixture", url: "https://panel.example.test/ispmgr")
        let local = try StorageRegistryBridge.ensureLocalComputer()
        let root = ProcessInfo.processInfo.environment[QADRENDataLocation.overrideVariable]!
        let selection = [BackupResource(category: "cron", provider_id: "all", kind: "object", rule: "include")]
        let id = try StorageRegistryBridge.saveBackupScenario(
            id: nil, name: "Archive fixture", sourceID: source, destinationID: local,
            destinationRoot: root + "/copy", sourceRoot: "/home/example", resources: selection,
            deletionMode: .simple, archiveVolumeBytes: 2_097_152, archiveKeepPrevious: 2
        )
        var saved = try StorageRegistryBridge.listScenarios().first { $0.id == id }!
        check(saved.archive_volume_bytes == 2_097_152 && saved.archiveEnabled, "archive size must cross the Swift/Rust bridge")
        check(saved.archive_keep_previous == 2, "previous-copy count must cross the bridge")
        check(saved.usesObjectRun, "archives must use the run action instead of a loose-file plan")
        try StorageRegistryBridge.saveBackupScenario(
            id: id, name: saved.name, sourceID: source, destinationID: local,
            destinationRoot: root + "/copy", sourceRoot: "/home/example", resources: selection,
            deletionMode: .simple, archiveVolumeBytes: 2_097_152, archiveKeepPrevious: nil
        )
        saved = try StorageRegistryBridge.listScenarios().first { $0.id == id }!
        check(saved.revision == 2 && saved.archiveEnabled && saved.archive_keep_previous == nil, "all copies must encode as explicit null")
        try StorageRegistryBridge.saveBackupScenario(
            id: id, name: saved.name, sourceID: source, destinationID: local,
            destinationRoot: root + "/copy", sourceRoot: "/home/example", resources: selection,
            deletionMode: .simple
        )
        saved = try StorageRegistryBridge.listScenarios().first { $0.id == id }!
        check(saved.revision == 3 && !saved.archiveEnabled, "disabling archives must persist a new revision")
        print("Scenario source-wins confirmation native tests passed")
    }
}
