package io.github.rustadministrator.rustadmin

internal enum class OutgoingSessionLifecycleState {
    ACTIVE,
    BACKGROUND,
    EXPIRING,
    CLOSED,
}

internal class OutgoingSessionLifecycle(
    private val backgroundTimeoutMs: Long,
) {
    var state = OutgoingSessionLifecycleState.CLOSED
        private set

    private var backgroundDeadlineMs = 0L

    fun attach() {
        state = OutgoingSessionLifecycleState.ACTIVE
        backgroundDeadlineMs = 0L
    }

    fun enterBackground(nowMs: Long): Boolean {
        if (state != OutgoingSessionLifecycleState.ACTIVE) return false
        state = OutgoingSessionLifecycleState.BACKGROUND
        backgroundDeadlineMs = nowMs + backgroundTimeoutMs
        return true
    }

    fun enterForeground(): Boolean {
        if (state != OutgoingSessionLifecycleState.BACKGROUND) return false
        state = OutgoingSessionLifecycleState.ACTIVE
        backgroundDeadlineMs = 0L
        return true
    }

    fun shouldExpire(nowMs: Long): Boolean {
        return state == OutgoingSessionLifecycleState.BACKGROUND &&
            backgroundDeadlineMs > 0L &&
            nowMs >= backgroundDeadlineMs
    }

    fun beginCleanup(): Boolean {
        if (state == OutgoingSessionLifecycleState.EXPIRING ||
            state == OutgoingSessionLifecycleState.CLOSED
        ) {
            return false
        }
        state = OutgoingSessionLifecycleState.EXPIRING
        backgroundDeadlineMs = 0L
        return true
    }

    fun close() {
        state = OutgoingSessionLifecycleState.CLOSED
        backgroundDeadlineMs = 0L
    }
}

/** What the service does with a session that the native side reports as not healthy. */
internal enum class UnhealthySessionAction(
    val closeReason: String?,
    val notifyFlutter: Boolean,
) {
    /** Keep the session and ask again at the next poll. */
    WAIT(null, false),

    /** Lost in the background: close it, Flutter starts a fresh one on return. */
    CLOSE_BACKGROUND("background-native-disconnect", true),

    /** Did not come back healthy from the background: the same. */
    CLOSE_AFTER_BACKGROUND("foreground-unhealthy", true),

    /** Lost on screen and not reconnected in time: close it; Flutter shows the error. */
    CLOSE_LOST("native-disconnect", false),
}

/**
 * Decides when a session that is not healthy is closed.
 *
 * A session lost on screen is not closed at once. Flutter shows the connection error with
 * its reconnect countdown (1 s at first, up to 30 s after repeated failures) and then
 * reconnects this same session. Closing removes the session, and the reconnect then finds
 * nothing to reconnect: the user was left with a "Connecting…" that never connected. So the
 * session is kept for [foregroundRetryGraceMs] after it was last healthy, long enough for
 * the longest countdown.
 */
internal class OutgoingSessionHealth(
    private val startupGraceMs: Long,
    private val foregroundRetryGraceMs: Long,
) {
    private var startupDeadlineMs = 0L
    private var retryDeadlineMs = 0L

    /** Whether a session lost on screen is being kept for its reconnect. */
    val waitingForReconnect: Boolean
        get() = retryDeadlineMs != 0L

    fun attach(nowMs: Long) {
        startupDeadlineMs = nowMs + startupGraceMs
        retryDeadlineMs = 0L
    }

    fun reset() {
        startupDeadlineMs = 0L
        retryDeadlineMs = 0L
    }

    /** The session is healthy: connected and heard from, or connecting. */
    fun healthy() = reset()

    fun unhealthy(
        nowMs: Long,
        background: Boolean,
        returnedFromBackground: Boolean,
    ): UnhealthySessionAction {
        // A session that has just been attached may not be registered yet.
        if (startupDeadlineMs != 0L && nowMs < startupDeadlineMs) {
            return UnhealthySessionAction.WAIT
        }
        if (background) return UnhealthySessionAction.CLOSE_BACKGROUND
        if (returnedFromBackground) return UnhealthySessionAction.CLOSE_AFTER_BACKGROUND
        if (retryDeadlineMs == 0L) {
            retryDeadlineMs = nowMs + foregroundRetryGraceMs
            return UnhealthySessionAction.WAIT
        }
        return if (nowMs < retryDeadlineMs) {
            UnhealthySessionAction.WAIT
        } else {
            UnhealthySessionAction.CLOSE_LOST
        }
    }
}

internal fun resolveTunnelOwnership(
    requested: Boolean,
    tunnelName: String,
    claimPending: (String) -> Boolean,
): Boolean {
    return requested && tunnelName.isNotBlank() && claimPending(tunnelName)
}

internal fun shouldTransferOwnedTunnel(
    currentOwnsTunnel: Boolean,
    currentTunnelName: String,
    pendingOwnsTunnel: Boolean,
    pendingTunnelName: String,
): Boolean {
    return currentOwnsTunnel &&
        pendingOwnsTunnel &&
        currentTunnelName.isNotBlank() &&
        currentTunnelName == pendingTunnelName
}
