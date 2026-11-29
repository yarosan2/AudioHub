import Foundation

/// Tracks how a Chromecast's latency changes over time, so a stereo pair stays aligned.
///
/// The speaker plays our live stream on its own clock. Its latency at any moment is
/// `seconds of audio we have sent − its reported playback position (currentTime)`. That
/// latency creeps when its clock differs from the Mac's (a few ppm ≈ 20 ms per hour) and jumps
/// when it rebuffers. AirPlay speakers follow the Mac's clock, so only Cast sides drift.
///
/// `correction` is the latency change since the reference point (when the user last set the
/// offset, or once playback has settled): add it to the delay of the *other* speaker.
/// Reports are noisy (measured on a Xiaomi speaker: ±7.5 ms per report), so the latency is the
/// median of a sliding window (121 reports ≈ 2 min; drift moves ~0.3 ms/min, so the lag is
/// small), a sudden jump (a rebuffer: the median of the last `jumpWindow` reports differs by
/// more than `jumpThreshold`) restarts the window from the recent reports so it is followed in
/// seconds rather than minutes, changes smaller than `deadband`
/// are ignored so residual noise doesn't make the offset wander, and reports while not
/// PLAYING (and the first `settle` seconds of playback, while the speaker fills its buffer)
/// are skipped.
struct DriftEstimator {
    /// Samples (seconds) in the median window.
    let window: Int
    /// Ignore the first seconds of playback while the speaker fills its buffer.
    let settle: TimeInterval
    /// Corrections change only when the estimate moves further than this (seconds).
    let deadband: Double

    private var samples: [Double] = []
    private var playingSince: TimeInterval?
    private(set) var reference: Double?
    private(set) var latency: Double?

    private(set) var correction: Double = 0

    let jumpWindow = 11
    let jumpThreshold = 0.05

    init(window: Int = 121, settle: TimeInterval = 15, deadband: Double = 0.001) {
        self.window = window
        self.settle = settle
        self.deadband = deadband
    }

    private static func median(_ a: ArraySlice<Double>) -> Double { a.sorted()[a.count / 2] }

    private mutating func update() {
        guard let reference, let latency else { correction = 0; return }
        let estimate = latency - reference
        if abs(estimate - correction) > deadband { correction = estimate }
    }

    /// Feed one report. `time` is a monotonic clock in seconds.
    mutating func add(time: TimeInterval, sent: Double, position: Double, playing: Bool) {
        guard playing else { playingSince = nil; return }
        if playingSince == nil { playingSince = time }
        guard time - playingSince! >= settle else { return }
        samples.append(sent - position)
        if samples.count > window { samples.removeFirst(samples.count - window) }
        if samples.count > jumpWindow * 2, let latency,
           abs(Self.median(samples.suffix(jumpWindow)) - latency) > jumpThreshold {
            samples = Array(samples.suffix(jumpWindow))    // a jump: follow the new level now
        }
        // Full window, or the short window right after a jump (once we already have a level).
        guard samples.count == window || (latency != nil && samples.count >= jumpWindow) else { return }
        latency = Self.median(samples[...])
        if reference == nil { reference = latency }
        update()
    }

    /// Best current latency: the full-window median, or a quick one from at least `jumpWindow`
    /// reports while the window is still filling (for aligning the speakers right away).
    var currentLatency: Double? {
        if let latency { return latency }
        return samples.count >= jumpWindow ? Self.median(samples[...]) : nil
    }

    /// Make the current latency the new zero (the user just lined the speakers up by ear).
    mutating func recalibrate() {
        reference = latency
        correction = 0
    }
}
