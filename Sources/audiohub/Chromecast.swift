import Foundation
import Network

struct CastDevice {
    let name: String
    let model: String
    /// The same speaker as seen through each network interface. A Mac with two NICs on one
    /// subnet can only reach it through some of them, so we try each in turn.
    var paths: [(endpoint: NWEndpoint, interface: NWInterface?)]
}

/// Finds Google Cast devices on the LAN via Bonjour (_googlecast._tcp).
enum CastDiscovery {
    static func scan(seconds: TimeInterval = 3) -> [CastDevice] {
        let browser = NWBrowser(for: .bonjourWithTXTRecord(type: "_googlecast._tcp", domain: nil), using: .tcp)
        var found: [CastDevice] = []
        let lock = NSLock()
        browser.browseResultsChangedHandler = { results, _ in
            var list: [CastDevice] = []
            for r in results {
                var name = "Chromecast", model = ""
                if case .bonjour(let txt) = r.metadata {
                    name = txt["fn"] ?? name
                    model = txt["md"] ?? ""
                }
                let ifaces: [NWInterface?] = r.interfaces.isEmpty ? [nil] : r.interfaces
                let paths = ifaces.map { (endpoint: r.endpoint, interface: $0) }
                if let i = list.firstIndex(where: { $0.name == name }) {
                    list[i].paths += paths
                } else {
                    list.append(CastDevice(name: name, model: model, paths: paths))
                }
            }
            lock.lock(); found = list; lock.unlock()
        }
        browser.start(queue: DispatchQueue(label: "audiohub.cast.browse"))
        Thread.sleep(forTimeInterval: seconds)
        browser.cancel()
        lock.lock(); defer { lock.unlock() }
        return found
    }
}

/// Minimal Google Cast v2 sender: TLS on port 8009, length-prefixed protobuf `CastMessage`
/// frames with JSON payloads. Launches the Default Media Receiver and makes it play our URL.
final class CastSession {
    private static let defaultReceiver = "CC1AD845"
    private enum NS {
        static let connection = "urn:x-cast:com.google.cast.tp.connection"
        static let heartbeat = "urn:x-cast:com.google.cast.tp.heartbeat"
        static let receiver = "urn:x-cast:com.google.cast.receiver"
        static let media = "urn:x-cast:com.google.cast.media"
    }

    let device: CastDevice
    private let queue = DispatchQueue(label: "audiohub.cast")
    private var connection: NWConnection?
    private var framer = CastFramer()
    private var requestID = 1
    private var transportID: String?
    private var sessionID: String?
    private var mediaSessionID: Int?
    private var statusPoll: DispatchSourceTimer?
    /// Playback position reports: (currentTime in the stream, playerState). Polled about once
    /// a second while a media session exists (and also sent by the speaker on state changes).
    var onPlayback: ((Double, String) -> Void)?
    /// Builds the media URL from (our LAN IP, the speaker's IP).
    private var mediaURL: ((String, String) -> String)?
    private var heartbeat: DispatchSourceTimer?
    var onStatus: ((String) -> Void)?
    /// Speaker volume 0…1 as reported by the device (also after changes made on the speaker itself).
    var onVolume: ((Double) -> Void)?

    init(device: CastDevice) { self.device = device }

    /// Connects and plays `url(localIP)`. The closure receives the Mac's LAN IP as seen on the
    /// path to the speaker, so the URL is reachable from it.
    func play(url: @escaping (_ localIP: String, _ speakerIP: String) -> String) {
        mediaURL = url
        queue.async { self.connect(pathIndex: 0) }
    }

    private func connect(pathIndex: Int) {
        guard pathIndex < device.paths.count else {
            onStatus?("could not reach \(device.name) through any network interface")
            return
        }
        let path = device.paths[pathIndex]
        let tls = NWProtocolTLS.Options()
        // Cast devices use self-signed certificates.
        sec_protocol_options_set_verify_block(tls.securityProtocolOptions, { _, _, done in done(true) }, queue)
        let params = NWParameters(tls: tls)
        if let iface = path.interface { params.requiredInterface = iface }
        if let ip = params.defaultProtocolStack.internetProtocol as? NWProtocolIP.Options { ip.version = .v4 }
        let c = NWConnection(to: path.endpoint, using: params)
        connection = c
        var settled = false
        let tryNext = { [weak self] (reason: String) in
            guard let self, !settled else { return }
            settled = true
            self.onStatus?("via \(path.interface?.name ?? "default"): \(reason), trying next interface")
            c.cancel()
            self.connect(pathIndex: pathIndex + 1)
        }
        queue.asyncAfter(deadline: .now() + 4) { if c.state != .ready { tryNext("timeout") } }
        c.stateUpdateHandler = { [weak self] state in
            guard let self else { return }
            switch state {
            case .ready:
                settled = true
                self.onStatus?("connected to \(self.device.name) via \(path.interface?.name ?? "default")")
                self.send(NS.connection, ["type": "CONNECT"], to: "receiver-0")
                self.send(NS.receiver, ["type": "LAUNCH", "appId": Self.defaultReceiver, "requestId": self.nextID()], to: "receiver-0")
                self.startHeartbeat()
                self.receive()
            case .failed(let e):
                if settled { self.onStatus?("cast connection lost: \(e)") } else { tryNext("\(e)") }
            case .waiting(let e): tryNext("\(e)")
            default: break
            }
        }
        c.start(queue: queue)
    }

    func stop() {
        queue.sync {
            if let sessionID { send(NS.receiver, ["type": "STOP", "sessionId": sessionID, "requestId": nextID()], to: "receiver-0") }
            heartbeat?.cancel()
            statusPoll?.cancel()
        }
        Thread.sleep(forTimeInterval: 0.3)
        connection?.cancel()
    }

    private var lastPlayerState: String?

    private func startStatusPolling() {
        let t = DispatchSource.makeTimerSource(queue: queue)
        t.schedule(deadline: .now() + 1, repeating: 1)
        t.setEventHandler { [weak self] in
            guard let self, let tid = self.transportID, let mid = self.mediaSessionID else { return }
            self.send(NS.media, ["type": "GET_STATUS", "mediaSessionId": mid, "requestId": self.nextID()], to: tid)
        }
        t.resume()
        statusPoll = t
    }

    func setVolume(_ level: Double) {
        queue.async {
            self.send(NS.receiver, ["type": "SET_VOLUME", "volume": ["level": level], "requestId": self.nextID()], to: "receiver-0")
        }
    }

    private func nextID() -> Int { requestID += 1; return requestID }

    private func startHeartbeat() {
        let t = DispatchSource.makeTimerSource(queue: queue)
        t.schedule(deadline: .now() + 5, repeating: 5)
        t.setEventHandler { [weak self] in self?.send(NS.heartbeat, ["type": "PING"], to: "receiver-0") }
        t.resume()
        heartbeat = t
    }

    private var localIP: String? { Self.ip(connection?.currentPath?.localEndpoint) }
    private var remoteIP: String? { Self.ip(connection?.currentPath?.remoteEndpoint) }

    private static func ip(_ endpoint: NWEndpoint?) -> String? {
        guard case .hostPort(let host, _)? = endpoint else { return nil }
        switch host {
        case .ipv4(let a): return "\(a)"
        case .ipv6(let a): return "[\(a)]"
        case .name(let n, _): return n
        @unknown default: return nil
        }
    }

    private func handle(namespace: String, source: String, json: [String: Any]) {
        let type = json["type"] as? String ?? ""
        switch (namespace, type) {
        case (NS.heartbeat, "PING"):
            send(NS.heartbeat, ["type": "PONG"], to: source)
        case (NS.receiver, "RECEIVER_STATUS"):
            if let vol = (json["status"] as? [String: Any])?["volume"] as? [String: Any] {
                onStatus?("speaker volume: \(vol["level"] ?? "?") muted: \(vol["muted"] ?? "?")")
                if let level = vol["level"] as? Double { onVolume?(level) }
            }
            let apps = (json["status"] as? [String: Any])?["applications"] as? [[String: Any]] ?? []
            guard transportID == nil,
                  let app = apps.first(where: { $0["appId"] as? String == Self.defaultReceiver }),
                  let tid = app["transportId"] as? String else { return }
            transportID = tid
            sessionID = app["sessionId"] as? String
            send(NS.connection, ["type": "CONNECT"], to: tid)
            guard let ip = localIP, let speaker = remoteIP, let url = mediaURL?(ip, speaker) else {
                onStatus?("cannot determine local IP"); return
            }
            onStatus?("loading \(url.replacingOccurrences(of: #"/[0-9a-f]{32}/"#, with: "/…/", options: .regularExpression))")
            send(NS.media, [
                "type": "LOAD", "requestId": nextID(), "autoplay": true, "currentTime": 0,
                "media": [
                    "contentId": url, "contentType": "audio/wav", "streamType": "LIVE",
                    "metadata": ["metadataType": 3, "title": "AudioHub", "artist": Host.current().localizedName ?? "Mac"],
                ],
            ], to: tid)
        case (NS.media, "MEDIA_STATUS"):
            guard let s = (json["status"] as? [[String: Any]])?.first else { break }
            if let id = s["mediaSessionId"] as? Int, mediaSessionID == nil {
                mediaSessionID = id
                startStatusPolling()
            }
            let state = s["playerState"] as? String
            if let state, state != lastPlayerState {
                lastPlayerState = state
                onStatus?("player: \(state)\((s["idleReason"] as? String).map { " (\($0))" } ?? "")")
            }
            if let t = s["currentTime"] as? Double { onPlayback?(t, state ?? lastPlayerState ?? "") }
        case (NS.media, "LOAD_FAILED"), (NS.media, "LOAD_CANCELLED"), (NS.media, "INVALID_REQUEST"),
             (NS.receiver, "LAUNCH_ERROR"):
            onStatus?("error: \(json)")
        default: break
        }
    }

    // MARK: Framing

    private func send(_ namespace: String, _ payload: [String: Any], to destination: String) {
        guard let json = try? JSONSerialization.data(withJSONObject: payload),
              let text = String(data: json, encoding: .utf8) else { return }
        var msg = Data()
        Proto.varintField(1, 0, into: &msg)                // protocol_version = CASTV2_1_0
        Proto.stringField(2, "sender-0", into: &msg)        // source_id
        Proto.stringField(3, destination, into: &msg)       // destination_id
        Proto.stringField(4, namespace, into: &msg)         // namespace
        Proto.varintField(5, 0, into: &msg)                 // payload_type = STRING
        Proto.stringField(6, text, into: &msg)              // payload_utf8
        var frame = Data()
        withUnsafeBytes(of: UInt32(msg.count).bigEndian) { frame.append(contentsOf: $0) }
        frame.append(msg)
        connection?.send(content: frame, completion: .contentProcessed { _ in })
    }

    private func receive() {
        connection?.receive(minimumIncompleteLength: 1, maximumLength: 65_536) { [weak self] data, _, done, err in
            guard let self else { return }
            if let data {
                do {
                    for body in try self.framer.feed(data) { self.handleFrame(body) }
                } catch {
                    self.onStatus?("cast protocol error: \(error); disconnecting")
                    self.connection?.cancel()
                    return
                }
            }
            if err == nil && !done { self.receive() } else { self.onStatus?("cast connection closed") }
        }
    }

    private func handleFrame(_ body: Data) {
        guard let fields = Proto.decodeStrings(body) else {
            onStatus?("ignored a malformed cast message (\(body.count) bytes)")
            return
        }
        if let ns = fields[4], let payload = fields[6],
           let obj = try? JSONSerialization.jsonObject(with: Data(payload.utf8)) as? [String: Any] {
            handle(namespace: ns, source: fields[2] ?? "receiver-0", json: obj)
        }
    }
}

/// Just enough protobuf for CastMessage.
enum Proto {
    static func varint(_ v: UInt64, into d: inout Data) {
        var v = v
        while v >= 0x80 { d.append(UInt8(v & 0x7F) | 0x80); v >>= 7 }
        d.append(UInt8(v))
    }
    static func varintField(_ n: UInt64, _ v: UInt64, into d: inout Data) { varint(n << 3, into: &d); varint(v, into: &d) }
    static func stringField(_ n: UInt64, _ s: String, into d: inout Data) {
        let b = Data(s.utf8)
        varint(n << 3 | 2, into: &d); varint(UInt64(b.count), into: &d); d.append(b)
    }
    /// Decodes the length-delimited fields of a protobuf message as UTF-8 strings, keyed by
    /// field number. Returns nil for malformed input (never traps): varints longer than 10 bytes
    /// or overflowing 64 bits, lengths beyond the message, truncated fields, field number 0,
    /// and wire types other than 0, 1, 2 and 5. Fixed-size fields are skipped. Non-UTF-8 bytes
    /// fields are left out, as before.
    static func decodeStrings(_ d: Data) -> [Int: String]? {
        var out: [Int: String] = [:]
        let bytes = [UInt8](d)
        var i = 0
        func readVarint() -> UInt64? {
            var r: UInt64 = 0
            for n in 0 ..< 10 {
                guard i < bytes.count else { return nil }        // truncated
                let b = bytes[i]; i += 1
                if n == 9 && b > 0x01 { return nil }             // would overflow 64 bits
                r |= UInt64(b & 0x7F) << UInt64(7 * n)
                if b < 0x80 { return r }
            }
            return nil                                           // more than 10 bytes
        }
        func skip(_ n: Int) -> Bool {
            guard bytes.count - i >= n else { return false }
            i += n
            return true
        }
        while i < bytes.count {
            guard let key = readVarint() else { return nil }
            let fieldNumber = key >> 3
            guard fieldNumber >= 1, fieldNumber <= 536_870_911 else { return nil }   // 2^29 - 1
            switch key & 7 {
            case 0: guard readVarint() != nil else { return nil }
            case 1: guard skip(8) else { return nil }
            case 2:
                guard let len = readVarint(), len <= UInt64(bytes.count - i) else { return nil }
                let n = Int(len)   // safe: bounded by the remaining byte count
                out[Int(fieldNumber)] = String(bytes: bytes[i ..< i + n], encoding: .utf8)
                i += n
            case 5: guard skip(4) else { return nil }
            default: return nil
            }
        }
        return out
    }
}

/// Splits the Cast byte stream into frames: 4-byte big-endian length + protobuf body.
/// The length is checked as soon as the header arrives, before any body is buffered,
/// so a peer cannot make us accumulate unbounded data.
struct CastFramer {
    /// Cast v2 caps messages at 64 KiB (kMaxMessageSize in Chromium's cast_channel).
    static let maxFrameSize = 65_536

    enum FrameError: Error, CustomStringConvertible {
        case tooLarge(Int)
        var description: String {
            switch self { case .tooLarge(let n): return "frame of \(n) bytes exceeds \(CastFramer.maxFrameSize)" }
        }
    }

    private var buffer = Data()

    mutating func feed(_ data: Data) throws -> [Data] {
        buffer.append(data)
        var frames: [Data] = []
        while buffer.count >= 4 {
            let len = Int(buffer.prefix(4).reduce(UInt32(0)) { $0 << 8 | UInt32($1) })
            guard len <= Self.maxFrameSize else { buffer.removeAll(); throw FrameError.tooLarge(len) }
            guard buffer.count >= 4 + len else { break }
            frames.append(buffer.subdata(in: buffer.startIndex + 4 ..< buffer.startIndex + 4 + len))
            buffer.removeFirst(4 + len)
        }
        return frames
    }
}
