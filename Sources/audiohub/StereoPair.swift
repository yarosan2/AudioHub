import Foundation

/// Splits a stereo stream between two speakers: left channel (as mono) to one sink,
/// right channel to the other. A delay line holds back the side that plays earlier,
/// since Chromecast and AirPlay buffer different amounts. Optional calibration clicks
/// replace the audio so the two speakers can be lined up by ear.
///
/// Changing the delay never jumps the read position: the old and new positions are
/// crossfaded over `fadeSeconds`, so moving the slider does not click.
final class StereoSplitSink: AudioSink {
    let left: AudioSink
    let right: AudioSink

    /// Milliseconds the right speaker's feed is held back; negative holds back the left.
    /// Set from the UI, read on the real-time thread.
    var delayMs: Double {
        get { Double(delayBox.value) }
        set { delayBox.value = Float(newValue) }
    }
    /// Automatic correction for clock drift / rebuffering, in ms, added to `delayMs`
    /// (positive holds back the right speaker). Set from the drift estimator.
    var correctionMs: Double {
        get { Double(correctionBox.value) }
        set { correctionBox.value = Float(newValue) }
    }
    /// Delay changes up to this size glide instead of crossfading.
    static let slewLimitMs = 5.0

    /// Replace audio with a short click once per second on both sides.
    var clicks: Bool {
        get { clicksBox.value != 0 }
        set { clicksBox.value = newValue ? 1 : 0 }
    }

    static let fadeSeconds = 0.03

    private let delayBox = AtomicFloat(0)
    private let correctionBox = AtomicFloat(0)
    private let clicksBox = AtomicFloat(0)
    private let capacity = 48_000 * 21          // up to ~20 s of delay at 48 kHz
    private let maxBlock = 16_384
    private let lineL: UnsafeMutablePointer<Float>
    private let lineR: UnsafeMutablePointer<Float>
    private let outL: UnsafeMutablePointer<Float>
    private let outR: UnsafeMutablePointer<Float>
    private var write = 0
    private var clickPos = 0
    private var tapL = DelayTap(), tapR = DelayTap()

    init(left: AudioSink, right: AudioSink) {
        self.left = left
        self.right = right
        lineL = .allocate(capacity: capacity); lineL.initialize(repeating: 0, count: capacity)
        lineR = .allocate(capacity: capacity); lineR.initialize(repeating: 0, count: capacity)
        outL = .allocate(capacity: maxBlock * 2); outL.initialize(repeating: 0, count: maxBlock * 2)
        outR = .allocate(capacity: maxBlock * 2); outR.initialize(repeating: 0, count: maxBlock * 2)
    }

    deinit { [lineL, lineR, outL, outR].forEach { $0.deallocate() } }

    func consume(_ stereo: UnsafePointer<Float>, frames: Int, sampleRate: Double) {
        let n = min(frames, maxBlock)
        let rate = Int(sampleRate)
        let ms = Double(delayBox.value) + Double(correctionBox.value)
        let delay = min(abs(ms) / 1000 * sampleRate, Double(capacity - maxBlock - 2))
        let fadeLen = max(Int(Self.fadeSeconds * sampleRate), 1)
        let slew = Self.slewLimitMs / 1000 * sampleRate
        tapL.retarget(ms < 0 ? delay : 0, fadeLength: fadeLen, slewLimit: slew)
        tapR.retarget(ms > 0 ? delay : 0, fadeLength: fadeLen, slewLimit: slew)
        let clicking = clicksBox.value != 0
        let clickLen = rate / 250             // 4 ms burst
        let halfPeriod = max(rate / 2_000, 1) // ~1 kHz square wave
        for f in 0 ..< n {
            var l = stereo[2 * f], r = stereo[2 * f + 1]
            if clicking {
                // A click every second; every 10th second a 300 ms beep instead, so the speakers
                // can't be lined up one whole click apart when the offset is several seconds.
                let p = clickPos % rate
                let isMarker = (clickPos / rate) % 10 == 0
                let len = isMarker ? rate * 3 / 10 : clickLen
                let c: Float = p < len ? ((p / halfPeriod) % 2 == 0 ? 0.5 : -0.5) : 0
                l = c; r = c
                clickPos += 1
            }
            lineL[write] = l
            lineR[write] = r
            let vl = tapL.next(from: lineL, write: write, capacity: capacity)
            let vr = tapR.next(from: lineR, write: write, capacity: capacity)
            outL[2 * f] = vl; outL[2 * f + 1] = vl
            outR[2 * f] = vr; outR[2 * f + 1] = vr
            write = (write + 1) % capacity
        }
        left.consume(outL, frames: n, sampleRate: sampleRate)
        right.consume(outR, frames: n, sampleRate: sampleRate)
    }
}

/// A read position `delay` samples behind the write position, fractional (linear
/// interpolation between neighbouring samples).
///
/// Changing the delay never jumps the read position:
/// - small changes (up to `slewLimit` samples, e.g. clock-drift corrections) glide: the read
///   position moves at most `maxSlewPerSample` per sample, i.e. playback runs at most 0.1 %
///   faster or slower for a moment — inaudible (under 2 cents of pitch);
/// - larger changes (the user moving the slider, a rebuffer) crossfade from the old position to
///   the new one; a change that arrives mid-fade starts once the current fade ends.
struct DelayTap {
    static let maxSlewPerSample = 0.001

    private(set) var delay: Double = 0
    private var target: Double = 0
    private var fadeFrom: Double = 0
    private var fadePos = 0
    private var fadeLen = 0
    private var pendingFadeLength = 1
    private var slewLimit: Double = 0

    mutating func retarget(_ newDelay: Double, fadeLength: Int, slewLimit: Double = 0) {
        target = newDelay
        pendingFadeLength = fadeLength
        self.slewLimit = slewLimit
    }

    /// Integer-sample convenience (older callers / tests).
    mutating func retarget(_ newDelay: Int, fadeLength: Int) {
        retarget(Double(newDelay), fadeLength: fadeLength, slewLimit: 0)
    }

    private mutating func startFade(_ length: Int) {
        fadeFrom = delay
        delay = target
        fadePos = 0
        fadeLen = length
    }

    private static func read(_ line: UnsafeMutablePointer<Float>, write: Int, capacity: Int, delay: Double) -> Float {
        let x = Double(write) - delay
        let base = x.rounded(.down)
        let f = Float(x - base)
        let i = ((Int(base) % capacity) + capacity) % capacity
        if f == 0 { return line[i] }
        return line[i] * (1 - f) + line[(i + 1) % capacity] * f
    }

    mutating func next(from line: UnsafeMutablePointer<Float>, write: Int, capacity: Int) -> Float {
        if fadeLen == 0, delay != target {
            let diff = target - delay
            if abs(diff) > slewLimit {
                startFade(pendingFadeLength)
            } else {
                delay += max(-Self.maxSlewPerSample, min(Self.maxSlewPerSample, diff))
            }
        }
        let current = Self.read(line, write: write, capacity: capacity, delay: delay)
        guard fadeLen > 0 else { return current }
        let old = Self.read(line, write: write, capacity: capacity, delay: fadeFrom)
        let t = Float(fadePos) / Float(fadeLen)
        fadePos += 1
        if fadePos >= fadeLen { fadeLen = 0 }
        return old * (1 - t) + current * t
    }
}
