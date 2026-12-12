import Foundation

/// Initial values for a schedule that the user is creating in Settings.
enum ScheduleDraft {
    /// The user must choose the days for a new weekly schedule explicitly.
    static let initialDaysMask: UInt8 = 0
}
