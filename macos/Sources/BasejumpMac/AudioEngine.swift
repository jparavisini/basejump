import AppKit
@preconcurrency import AVFoundation
import CoreAudio
import Darwin
import Foundation
import os

private func monotonicSeconds() -> TimeInterval {
    Double(clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW)) / 1_000_000_000.0
}

/// Clean, rock-solid macOS audio engine built for overnight / sleep-wake reliability:
/// - Plain `AVAudioEngine` 16 kHz mono mic capture (never forces VoiceProcessingIO / HFP
///   Bluetooth degradation or multi-channel AUHAL errors).
/// - Dedicated `AVAudioPlayer` for Kokoro TTS WAV playback (natively handles 24 kHz WAVs at
///   full fidelity without conflicting with mic hardware formats).
/// - Automatic half-duplex echo guard: suppresses VAD chunks during TTS playback (+300 ms
///   room decay) using a realtime-safe lock so the audio tap thread never contends with HAL I/O.
/// - Self-healing lifecycle: pauses cleanly on macOS sleep, recovers with exponential backoff
///   on wake, `AVAudioEngineConfigurationChange`, CoreAudio default-input-device switches
///   (AirPods / USB / monitor mic), or stalled tap callbacks.
final class AudioEngine: @unchecked Sendable {
    private struct TapState {
        var suppressMicUntil: TimeInterval = 0
        var isPlayerActive: Bool = false
        var lastTapAt: TimeInterval = 0
        var lastMediaCheckAt: TimeInterval = 0
        var cachedMediaPlaying: Bool = false
        var onPcmChunk: (@Sendable ([Int16]) -> Void)?
        var onMicSuppressed: (@Sendable () -> Void)?
        var onCaptureRecovered: (@Sendable () -> Void)?
        var onCaptureError: (@Sendable (String) -> Void)?
    }

    private let tapState = OSAllocatedUnfairLock(initialState: TapState())
    private let lifecycleQueue = DispatchQueue(label: "basejump.audio.lifecycle", qos: .userInitiated)
    private static let lifecycleQueueKey = DispatchSpecificKey<UInt8>()

    // Owned exclusively by `lifecycleQueue`.
    private var engine: AVAudioEngine?
    private var engineConfigObserver: NSObjectProtocol?
    private var audioPlayer: AVAudioPlayer?
    private var playbackDelegate: AudioPlaybackDelegate?
    private var wantsCapture: Bool = false
    private var isCapturing: Bool = false
    private var isAsleep: Bool = false
    private var captureGeneration: UInt64 = 0
    private var recoveryWorkItem: DispatchWorkItem?
    private var watchdogTimer: DispatchSourceTimer?
    private var workspaceObservers: [NSObjectProtocol] = []
    private var defaultInputListenerBlock: AudioObjectPropertyListenerBlock?
    private var defaultInputListenerInstalled: Bool = false
    private var consecutiveWatchdogRecoveries: Int = 0

    private static let recoveryBackoffSeconds: [TimeInterval] = [0.35, 1.0, 2.5, 5.0, 10.0]

    var onPcmChunk: (@Sendable ([Int16]) -> Void)? {
        get { tapState.withLock { $0.onPcmChunk } }
        set { tapState.withLock { $0.onPcmChunk = newValue } }
    }

    var onMicSuppressed: (@Sendable () -> Void)? {
        get { tapState.withLock { $0.onMicSuppressed } }
        set { tapState.withLock { $0.onMicSuppressed = newValue } }
    }

    /// Invoked after the mic engine automatically recovers from sleep/wake or a device switch.
    var onCaptureRecovered: (@Sendable () -> Void)? {
        get { tapState.withLock { $0.onCaptureRecovered } }
        set { tapState.withLock { $0.onCaptureRecovered = newValue } }
    }

    /// Invoked only if background recovery exhausts all retries (never on transient glitches).
    var onCaptureError: (@Sendable (String) -> Void)? {
        get { tapState.withLock { $0.onCaptureError } }
        set { tapState.withLock { $0.onCaptureError = newValue } }
    }

    init() {
        lifecycleQueue.setSpecific(key: Self.lifecycleQueueKey, value: 1)
        lifecycleQueue.async { [weak self] in
            self?.installSystemObserversLocked()
        }
    }

    deinit {
        let cleanup = {
            for obs in self.workspaceObservers {
                NSWorkspace.shared.notificationCenter.removeObserver(obs)
            }
            self.workspaceObservers.removeAll()
            if self.defaultInputListenerInstalled, let block = self.defaultInputListenerBlock {
                var addr = Self.defaultInputAddress()
                AudioObjectRemovePropertyListenerBlock(
                    AudioObjectID(kAudioObjectSystemObject),
                    &addr,
                    self.lifecycleQueue,
                    block
                )
                self.defaultInputListenerInstalled = false
                self.defaultInputListenerBlock = nil
            }
            self.recoveryWorkItem?.cancel()
            self.recoveryWorkItem = nil
            self.stopWatchdogLocked()
            self.teardownEngineLocked()
            self.stopPlaybackLocked()
        }
        if DispatchQueue.getSpecific(key: Self.lifecycleQueueKey) != nil {
            cleanup()
        } else {
            lifecycleQueue.sync(execute: cleanup)
        }
    }

    static func requestMicPermission(completion: @escaping @Sendable (Bool) -> Void) {
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized:
            completion(true)
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: .audio) { granted in
                completion(granted)
            }
        default:
            completion(false)
        }
    }

    /// Starts 16 kHz mono mic capture asynchronously off the main thread so CoreAudio HAL
    /// startup never stalls the UI.
    func startCapture(enableAec: Bool = false, completion: (@Sendable (Error?) -> Void)? = nil) {
        // Deliberately keep VoiceProcessingIO off for universal mic/Bluetooth reliability;
        // echo prevention is handled via half-duplex gating while `AVAudioPlayer` speaks.
        _ = enableAec

        lifecycleQueue.async { [weak self] in
            guard let self else { return }
            self.wantsCapture = true
            self.consecutiveWatchdogRecoveries = 0
            self.captureGeneration &+= 1
            self.recoveryWorkItem?.cancel()
            self.recoveryWorkItem = nil
            let gen = self.captureGeneration

            if self.isCapturing {
                completion?(nil)
                return
            }

            if self.isAsleep {
                // Will automatically start when macOS wakes.
                completion?(nil)
                return
            }

            do {
                try self.startEngineLocked()
                self.startWatchdogLocked()
                completion?(nil)
            } catch {
                fputs("[audio] initial mic start failed (scheduling background recovery): \(error.localizedDescription)\n", stderr)
                self.scheduleRecoveryLocked(
                    reason: "initial-start",
                    generation: gen,
                    attempt: 0,
                    notifyOnFailure: false
                )
                completion?(error)
            }
        }
    }

    func stopCapture(sync: Bool = false) {
        let work: @Sendable () -> Void = {
            self.wantsCapture = false
            self.captureGeneration &+= 1
            self.recoveryWorkItem?.cancel()
            self.recoveryWorkItem = nil
            self.stopWatchdogLocked()
            self.teardownEngineLocked()
            self.stopPlaybackLocked()
        }
        if sync {
            lifecycleQueue.sync(execute: work)
        } else {
            lifecycleQueue.async(execute: work)
        }
    }

    func playWav(_ data: Data) {
        lifecycleQueue.async { [weak self] in
            guard let self, !self.isAsleep else { return }
            self.stopPlaybackLocked()
            do {
                let player = try AVAudioPlayer(data: data)
                let delegate = AudioPlaybackDelegate(
                    onFinish: { [weak self] finishedPlayer in
                        self?.handlePlaybackFinished(finishedPlayer)
                    },
                    onError: { [weak self] failedPlayer, error in
                        self?.handlePlaybackError(failedPlayer, error: error)
                    }
                )
                player.delegate = delegate
                player.prepareToPlay()
                let duration = max(0, player.duration)
                self.tapState.withLock {
                    $0.isPlayerActive = true
                    $0.suppressMicUntil = monotonicSeconds() + duration + 0.30
                }
                if player.play() {
                    self.audioPlayer = player
                    self.playbackDelegate = delegate
                } else {
                    self.audioPlayer = nil
                    self.playbackDelegate = nil
                    self.tapState.withLock {
                        $0.isPlayerActive = false
                        $0.suppressMicUntil = 0
                    }
                    fputs("[audio] TTS playback failed to start on current output device\n", stderr)
                }
            } catch {
                self.audioPlayer = nil
                self.playbackDelegate = nil
                self.tapState.withLock {
                    $0.isPlayerActive = false
                    $0.suppressMicUntil = 0
                }
                fputs("[audio] TTS playback failed: \(error.localizedDescription)\n", stderr)
            }
        }
    }

    func stopPlayback() {
        lifecycleQueue.async { [weak self] in
            self?.stopPlaybackLocked()
        }
    }

    private func handlePlaybackFinished(_ player: AVAudioPlayer) {
        lifecycleQueue.async { [weak self] in
            guard let self, self.audioPlayer === player else { return }
            self.audioPlayer = nil
            self.playbackDelegate = nil
            // Keep a short 280 ms room-decay guard after the last sample finishes.
            let decayDeadline = monotonicSeconds() + 0.28
            self.tapState.withLock {
                $0.isPlayerActive = false
                $0.suppressMicUntil = decayDeadline
            }
        }
    }

    private func handlePlaybackError(_ player: AVAudioPlayer, error: Error?) {
        lifecycleQueue.async { [weak self] in
            guard let self, self.audioPlayer === player else { return }
            self.audioPlayer = nil
            self.playbackDelegate = nil
            self.tapState.withLock {
                $0.isPlayerActive = false
                $0.suppressMicUntil = 0
            }
            if let error {
                fputs("[audio] TTS decode error: \(error.localizedDescription)\n", stderr)
            }
        }
    }

    /// Fast (~0.05 ms, cached 350 ms) CoreAudio check for whether the Mac's default output
    /// device is actively playing audio (Spotify, YouTube, TTS, etc.).
    /// Safe to call from background worker queues (never call on the realtime audio tap thread).
    func isSystemAudioPlaying() -> Bool {
        let now = monotonicSeconds()
        let cached: Bool? = tapState.withLock { s in
            (now - s.lastMediaCheckAt) < 0.35 ? s.cachedMediaPlaying : nil
        }
        if let cached { return cached }

        let running = Self.queryDefaultOutputRunning()
        tapState.withLock { s in
            s.lastMediaCheckAt = now
            s.cachedMediaPlaying = running
        }
        return running
    }

    // MARK: - Lifecycle & Recovery (all methods below run on `lifecycleQueue`)

    private func installSystemObserversLocked() {
        let ws = NSWorkspace.shared.notificationCenter

        let sleepObs = ws.addObserver(
            forName: NSWorkspace.willSleepNotification,
            object: nil,
            queue: nil
        ) { [weak self] _ in
            self?.lifecycleQueue.async { [weak self] in
                guard let self else { return }
                self.isAsleep = true
                self.recoveryWorkItem?.cancel()
                self.recoveryWorkItem = nil
                self.stopWatchdogLocked()
                self.stopPlaybackLocked()
                if self.isCapturing || self.engine != nil {
                    fputs("[audio] pausing mic capture for macOS sleep\n", stderr)
                    self.teardownEngineLocked()
                }
            }
        }

        let wakeObs = ws.addObserver(
            forName: NSWorkspace.didWakeNotification,
            object: nil,
            queue: nil
        ) { [weak self] _ in
            self?.lifecycleQueue.async { [weak self] in
                guard let self else { return }
                self.isAsleep = false
                self.consecutiveWatchdogRecoveries = 0
                guard self.wantsCapture else { return }
                fputs("[audio] macOS woke — scheduling mic capture recovery\n", stderr)
                self.captureGeneration &+= 1
                let gen = self.captureGeneration
                // Give Bluetooth/USB/built-in audio HAL ~0.55s to finish enumerating after wake.
                self.scheduleRecoveryLocked(
                    reason: "wake",
                    generation: gen,
                    attempt: 0,
                    initialDelay: 0.55,
                    notifyOnFailure: true
                )
            }
        }

        workspaceObservers = [sleepObs, wakeObs]

        var addr = Self.defaultInputAddress()
        let block: AudioObjectPropertyListenerBlock = { [weak self] _, _ in
            guard let self else { return }
            guard self.wantsCapture, !self.isAsleep else { return }
            fputs("[audio] default input device changed — rebinding mic tap\n", stderr)
            self.consecutiveWatchdogRecoveries = 0
            self.captureGeneration &+= 1
            let gen = self.captureGeneration
            self.scheduleRecoveryLocked(
                reason: "default-input-change",
                generation: gen,
                attempt: 0,
                initialDelay: 0.40,
                notifyOnFailure: true
            )
        }
        let status = AudioObjectAddPropertyListenerBlock(
            AudioObjectID(kAudioObjectSystemObject),
            &addr,
            lifecycleQueue,
            block
        )
        if status == noErr {
            defaultInputListenerBlock = block
            defaultInputListenerInstalled = true
        }
    }

    private func startEngineLocked() throws {
        teardownEngineLocked()

        let newEngine = AVAudioEngine()
        let input = newEngine.inputNode
        try? input.setVoiceProcessingEnabled(false)

        let hwFormat = input.outputFormat(forBus: 0)
        guard hwFormat.sampleRate > 0, hwFormat.channelCount > 0,
              let targetFormat = AVAudioFormat(
                  commonFormat: .pcmFormatInt16,
                  sampleRate: 16_000,
                  channels: 1,
                  interleaved: true
              ),
              let converter = AVAudioConverter(from: hwFormat, to: targetFormat)
        else {
            throw NSError(
                domain: "BasejumpAudio",
                code: 1,
                userInfo: [NSLocalizedDescriptionKey: "No active audio input format available (device initializing or disconnected)"]
            )
        }

        let bufferFrames: AVAudioFrameCount = max(1024, AVAudioFrameCount(hwFormat.sampleRate * 0.08))
        let now = monotonicSeconds()
        tapState.withLock { $0.lastTapAt = now }

        input.removeTap(onBus: 0)
        input.installTap(onBus: 0, bufferSize: bufferFrames, format: hwFormat) { [weak self] buffer, _ in
            guard let self else { return }
            let ts = monotonicSeconds()
            let (suppressed, onSuppressed, onChunk) = self.tapState.withLock { s -> (Bool, (@Sendable () -> Void)?, (@Sendable ([Int16]) -> Void)?) in
                s.lastTapAt = ts
                let isSuppressed = s.isPlayerActive || ts < s.suppressMicUntil
                return (isSuppressed, s.onMicSuppressed, s.onPcmChunk)
            }

            if suppressed {
                onSuppressed?()
                return
            }

            let ratio = 16_000.0 / hwFormat.sampleRate
            let outCapacity = AVAudioFrameCount(Double(buffer.frameLength) * ratio) + 64
            guard let outBuf = AVAudioPCMBuffer(pcmFormat: targetFormat, frameCapacity: outCapacity) else {
                return
            }

            nonisolated(unsafe) var consumed = false
            var convError: NSError?
            let status = converter.convert(to: outBuf, error: &convError) { _, outStatus in
                if consumed {
                    outStatus.pointee = .noDataNow
                    return nil
                }
                consumed = true
                outStatus.pointee = .haveData
                return buffer
            }

            if status == .error || status == .endOfStream {
                converter.reset()
                if status == .error { return }
            }
            guard outBuf.frameLength > 0, let int16Ptr = outBuf.int16ChannelData?[0] else { return }
            let count = Int(outBuf.frameLength)
            let samples = Array(UnsafeBufferPointer(start: int16Ptr, count: count))
            onChunk?(samples)
        }

        newEngine.prepare()
        try newEngine.start()

        let engineBox = WeakAudioEngineBox(newEngine)
        engineConfigObserver = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange,
            object: newEngine,
            queue: nil
        ) { [weak self] _ in
            self?.lifecycleQueue.async { [weak self] in
                guard let self,
                      let changedEngine = engineBox.engine,
                      self.engine === changedEngine,
                      self.wantsCapture,
                      !self.isAsleep
                else { return }
                fputs("[audio] AVAudioEngineConfigurationChange — scheduling mic recovery\n", stderr)
                self.consecutiveWatchdogRecoveries = 0
                self.captureGeneration &+= 1
                let gen = self.captureGeneration
                self.scheduleRecoveryLocked(
                    reason: "config-change",
                    generation: gen,
                    attempt: 0,
                    notifyOnFailure: true
                )
            }
        }

        self.engine = newEngine
        self.isCapturing = true
    }

    private func teardownEngineLocked() {
        if let obs = engineConfigObserver {
            NotificationCenter.default.removeObserver(obs)
            engineConfigObserver = nil
        }
        if let old = engine {
            old.inputNode.removeTap(onBus: 0)
            old.stop()
            old.reset()
            engine = nil
        }
        isCapturing = false
    }

    private func stopPlaybackLocked() {
        if let p = audioPlayer {
            p.delegate = nil
            if p.isPlaying {
                p.stop()
            }
            audioPlayer = nil
        }
        playbackDelegate = nil
        tapState.withLock {
            $0.isPlayerActive = false
            $0.suppressMicUntil = 0
        }
    }

    private func scheduleRecoveryLocked(
        reason: String,
        generation: UInt64,
        attempt: Int,
        initialDelay: TimeInterval? = nil,
        notifyOnFailure: Bool
    ) {
        recoveryWorkItem?.cancel()
        recoveryWorkItem = nil

        guard wantsCapture, !isAsleep, generation == captureGeneration else { return }
        let delay = initialDelay ?? Self.recoveryBackoffSeconds[min(attempt, Self.recoveryBackoffSeconds.count - 1)]

        let work = DispatchWorkItem { [weak self] in
            guard let self else { return }
            guard generation == self.captureGeneration else { return }
            self.recoveryWorkItem = nil
            guard self.wantsCapture, !self.isAsleep else { return }

            do {
                try self.startEngineLocked()
                self.startWatchdogLocked()
                fputs("[audio] mic capture recovered (\(reason), attempt \(attempt + 1))\n", stderr)
                let cb = self.tapState.withLock { $0.onCaptureRecovered }
                cb?()
            } catch {
                fputs("[audio] mic recovery attempt \(attempt + 1) failed (\(reason)): \(error.localizedDescription)\n", stderr)
                let nextAttempt = attempt + 1
                if nextAttempt < Self.recoveryBackoffSeconds.count {
                    self.scheduleRecoveryLocked(
                        reason: reason,
                        generation: generation,
                        attempt: nextAttempt,
                        notifyOnFailure: notifyOnFailure
                    )
                } else {
                    fputs("[audio] mic recovery paused after \(nextAttempt) attempts; waiting for next device change or wake\n", stderr)
                    if notifyOnFailure {
                        let errCb = self.tapState.withLock { $0.onCaptureError }
                        errCb?("Microphone unavailable after audio change — reconnect mic or toggle mute.")
                    }
                }
            }
        }
        recoveryWorkItem = work
        lifecycleQueue.asyncAfter(deadline: .now() + delay, execute: work)
    }

    private func startWatchdogLocked() {
        guard watchdogTimer == nil else { return }
        let timer = DispatchSource.makeTimerSource(queue: lifecycleQueue)
        timer.schedule(deadline: .now() + 10.0, repeating: 10.0, leeway: .seconds(2))
        timer.setEventHandler { [weak self] in
            self?.checkTapHealthLocked()
        }
        timer.resume()
        watchdogTimer = timer
    }

    private func stopWatchdogLocked() {
        watchdogTimer?.cancel()
        watchdogTimer = nil
    }

    private func checkTapHealthLocked() {
        guard wantsCapture, !isAsleep, recoveryWorkItem == nil else { return }
        let engineRunning = engine?.isRunning ?? false
        let lastTap = tapState.withLock { $0.lastTapAt }
        let silentFor = monotonicSeconds() - lastTap

        if engineRunning && silentFor < 10.0 {
            consecutiveWatchdogRecoveries = 0
            return
        }

        // Avoid thrashing indefinitely if hardware is genuinely gone; next wake/device change resets counter.
        guard consecutiveWatchdogRecoveries < 3 else { return }
        consecutiveWatchdogRecoveries += 1
        fputs("[audio] watchdog detected stalled mic tap (running=\(engineRunning), silent=\(String(format: "%.1fs", silentFor))) — recovering\n", stderr)
        captureGeneration &+= 1
        let gen = captureGeneration
        scheduleRecoveryLocked(
            reason: "watchdog",
            generation: gen,
            attempt: 0,
            initialDelay: 0.25,
            notifyOnFailure: false
        )
    }

    private static func defaultInputAddress() -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDefaultInputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
    }

    private static func queryDefaultOutputRunning() -> Bool {
        var defaultDeviceID = AudioDeviceID(0)
        var size = UInt32(MemoryLayout<AudioDeviceID>.size)
        var addr = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDefaultOutputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        let err1 = AudioObjectGetPropertyData(
            AudioObjectID(kAudioObjectSystemObject),
            &addr,
            0,
            nil,
            &size,
            &defaultDeviceID
        )
        guard err1 == noErr, defaultDeviceID != 0 else { return false }

        var isRunning: UInt32 = 0
        var runSize = UInt32(MemoryLayout<UInt32>.size)
        var runAddr = AudioObjectPropertyAddress(
            mSelector: kAudioDevicePropertyDeviceIsRunningSomewhere,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        let err2 = AudioObjectGetPropertyData(
            defaultDeviceID,
            &runAddr,
            0,
            nil,
            &runSize,
            &isRunning
        )
        return err2 == noErr && isRunning != 0
    }
}

private final class AudioPlaybackDelegate: NSObject, AVAudioPlayerDelegate, @unchecked Sendable {
    private let onFinish: @Sendable (AVAudioPlayer) -> Void
    private let onError: @Sendable (AVAudioPlayer, Error?) -> Void

    nonisolated init(
        onFinish: @escaping @Sendable (AVAudioPlayer) -> Void,
        onError: @escaping @Sendable (AVAudioPlayer, Error?) -> Void
    ) {
        self.onFinish = onFinish
        self.onError = onError
        super.init()
    }

    nonisolated func audioPlayerDidFinishPlaying(_ player: AVAudioPlayer, successfully flag: Bool) {
        _ = flag
        onFinish(player)
    }

    nonisolated func audioPlayerDecodeErrorDidOccur(_ player: AVAudioPlayer, error: Error?) {
        onError(player, error)
    }
}

private final class WeakAudioEngineBox: @unchecked Sendable {
    weak var engine: AVAudioEngine?

    init(_ engine: AVAudioEngine) {
        self.engine = engine
    }
}
