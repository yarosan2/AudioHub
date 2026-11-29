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
/// seconds rather than minutes. A window median describes the latency at the window's centre,
/// about a minute ago; with steady drift that lags by ~1–2 ms, so the drift rate is estimated
/// from medians at least `slopeSpan` apart and the latency is extrapolated to now. Changes
/// smaller than `deadband`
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
    private var sampleTimes: [TimeInterval] = []
    /// (window-centre time, median) history for the drift rate.
    private var centres: [(time: TimeInterval, latency: Double)] = []
    let slopeSpan: TimeInterval = 300
    /// Estimated drift rate (seconds of latency per second); 0 until `slopeSpan` of history.
    private(set) var rate: Double = 0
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
        sampleTimes.append(time)
        if samples.count > window {
            samples.removeFirst(samples.count - window)
            sampleTimes.removeFirst(sampleTimes.count - window)
        }
        if samples.count > jumpWindow * 2, let latency,
           abs(Self.median(samples.suffix(jumpWindow)) - latency) > jumpThreshold {
            samples = Array(samples.suffix(jumpWindow))    // a jump: follow the new level now
            sampleTimes = Array(sampleTimes.suffix(jumpWindow))
            centres.removeAll()                            // the old trend no longer applies
            rate = 0
        }
        // An estimate from `jumpWindow` reports on; the window grows to its full size.
        guard samples.count >= jumpWindow else { return }
        let median = Self.median(samples[...])
        let centre = (sampleTimes.first! + sampleTimes.last!) / 2
        centres.append((centre, median))
        centres.removeAll { centre - $0.time > slopeSpan * 3 }
        if let oldest = centres.first, centre - oldest.time >= slopeSpan {
            rate = max(-1e-4, min(1e-4, (median - oldest.latency) / (centre - oldest.time)))   // ≤ 100 ppm
        }
        latency = median + rate * (time - centre)          // extrapolated from the window centre to now
        // Without a user calibration, wait for a full window so the reference is precise.
        if reference == nil, samples.count >= window { reference = latency }
        update()
    }

    /// Best current latency (available after `jumpWindow` reports; more precise as the window fills).
    var currentLatency: Double? { latency }

    /// Make the current latency the new zero (the user just lined the speakers up by ear).
    /// The reference is the *same* estimate an auto-align just used, so its error cancels: the
    /// offset then always equals the difference of the two sides' current estimates.
    mutating func recalibrate() {
        reference = latency
        correction = 0
    }
}

/// Stereo-pair offset arithmetic, separate from UI and networking so it can be tested end to end.
///
/// `appliedMs` > 0 holds back the right speaker, < 0 the left. Each side's latency is measured
/// (Chromecast) or fixed (AirPlay). Alignment means
///     latencyL + delayL == latencyR + delayR,
/// so the offset is latencyL − latencyR, and when a side's latency grows by Δ (drift, rebuffer)
/// the offset must change by +Δ for the left side and −Δ for the right.
struct PairAligner {
    private(set) var baseMs: Double
    private(set) var driftMs: Double = 0
    private(set) var autoDrift: Bool
    let fixedLatencyL: Double?
    let fixedLatencyR: Double?
    private(set) var left = DriftEstimator()
    private(set) var right = DriftEstimator()

    init(baseMs: Double, autoDrift: Bool = true, fixedLatencyL: Double? = nil, fixedLatencyR: Double? = nil) {
        self.baseMs = baseMs
        self.autoDrift = autoDrift
        self.fixedLatencyL = fixedLatencyL
        self.fixedLatencyR = fixedLatencyR
    }

    /// The offset to apply: the user's setting plus the automatic correction.
    var appliedMs: Double { baseMs + driftMs }
    var latencyL: Double? { fixedLatencyL ?? left.currentLatency }
    var latencyR: Double? { fixedLatencyR ?? right.currentLatency }
    var canAutoAlign: Bool { latencyL != nil && latencyR != nil }

    /// The user set the offset: that alignment becomes the reference for drift.
    mutating func setOffset(_ ms: Double) {
        baseMs = max(-20_000, min(20_000, ms))
        left.recalibrate(); right.recalibrate()
        driftMs = 0
    }

    mutating func autoAlign() {
        guard let l = latencyL, let r = latencyR else { return }
        setOffset(((l - r) * 1000).rounded())
    }

    mutating func setAutoDrift(_ on: Bool) {
        autoDrift = on
        updateDrift()
    }

    /// A playback report from the Chromecast on the given side (`time`: monotonic seconds).
    mutating func report(leftSide: Bool, time: TimeInterval, sent: Double, position: Double, playing: Bool) {
        if leftSide { left.add(time: time, sent: sent, position: position, playing: playing) }
        else { right.add(time: time, sent: sent, position: position, playing: playing) }
        updateDrift()
    }

    private mutating func updateDrift() {
        driftMs = autoDrift ? (left.correction - right.correction) * 1000 : 0
    }
}

/// Persists the user's stereo-pair offset — never the automatic correction on top of it, which
/// only describes the current session's drift and would otherwise turn into a manual offset on
/// the next launch.
struct PairOffsetStore {
    static let key = "pairBaseMs"
    /// Before 0.5.2 the applied offset (user setting + drift) was stored under this key.
    static let legacyKey = "pairDelayMs"
    let defaults: UserDefaults

    func load() -> Double {
        if let v = defaults.object(forKey: Self.key) as? Double { return v }
        return defaults.double(forKey: Self.legacyKey)
    }

    func save(_ aligner: PairAligner) {
        if defaults.object(forKey: Self.key) as? Double != aligner.baseMs {
            defaults.set(aligner.baseMs, forKey: Self.key)
        }
    }
}
