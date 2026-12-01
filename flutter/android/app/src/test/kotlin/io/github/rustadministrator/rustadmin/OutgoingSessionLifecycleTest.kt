package io.github.rustadministrator.rustadmin

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class OutgoingSessionLifecycleTest {
    @Test
    fun backgroundDeadlineExpiresAtConfiguredTimeout() {
        val lifecycle = OutgoingSessionLifecycle(backgroundTimeoutMs = 30_000)
        lifecycle.attach()
        assertTrue(lifecycle.enterBackground(nowMs = 1_000))
        assertFalse(lifecycle.shouldExpire(nowMs = 30_999))
        assertTrue(lifecycle.shouldExpire(nowMs = 31_000))
    }

    @Test
    fun foregroundReturnCancelsPendingDeadline() {
        val lifecycle = OutgoingSessionLifecycle(backgroundTimeoutMs = 30_000)
        lifecycle.attach()
        lifecycle.enterBackground(nowMs = 1_000)

        assertTrue(lifecycle.enterForeground())
        assertFalse(lifecycle.shouldExpire(nowMs = 40_000))
        assertEquals(OutgoingSessionLifecycleState.ACTIVE, lifecycle.state)
    }

    @Test
    fun expiringSessionCannotBeResurrected() {
        val lifecycle = OutgoingSessionLifecycle(backgroundTimeoutMs = 30_000)
        lifecycle.attach()
        lifecycle.enterBackground(nowMs = 1_000)

        assertTrue(lifecycle.beginCleanup())
        assertFalse(lifecycle.enterForeground())
        assertFalse(lifecycle.enterBackground(nowMs = 2_000))
        assertFalse(lifecycle.beginCleanup())
        assertEquals(OutgoingSessionLifecycleState.EXPIRING, lifecycle.state)

        lifecycle.close()
        assertEquals(OutgoingSessionLifecycleState.CLOSED, lifecycle.state)
    }

    private fun health() = OutgoingSessionHealth(
        startupGraceMs = 10_000,
        foregroundRetryGraceMs = 45_000,
    )

    /**
     * A connection lost on screen: Flutter reconnects the same session after its countdown.
     * The session used to be closed at the first poll, a second after the loss, and the
     * reconnect then found no session.
     */
    @Test
    fun sessionLostOnScreenIsKeptForItsReconnect() {
        val health = health()
        health.attach(nowMs = 0)
        health.healthy()

        assertEquals(
            UnhealthySessionAction.WAIT,
            health.unhealthy(nowMs = 100_000, background = false, returnedFromBackground = false),
        )
        assertTrue(health.waitingForReconnect)
        // Through the longest countdown, 30 s.
        assertEquals(
            UnhealthySessionAction.WAIT,
            health.unhealthy(nowMs = 131_000, background = false, returnedFromBackground = false),
        )
        assertEquals(
            UnhealthySessionAction.WAIT,
            health.unhealthy(nowMs = 144_999, background = false, returnedFromBackground = false),
        )
        // Nobody reconnected it: closed as before, without a fresh session.
        val closed =
            health.unhealthy(nowMs = 145_000, background = false, returnedFromBackground = false)
        assertEquals(UnhealthySessionAction.CLOSE_LOST, closed)
        assertEquals("native-disconnect", closed.closeReason)
        assertFalse(closed.notifyFlutter)
    }

    @Test
    fun reconnectedSessionStartsAFreshWaitAtItsNextLoss() {
        val health = health()
        health.attach(nowMs = 0)
        health.healthy()
        health.unhealthy(nowMs = 100_000, background = false, returnedFromBackground = false)

        // The reconnect attempt: connecting counts as healthy.
        health.healthy()
        assertFalse(health.waitingForReconnect)
        // It failed 40 s later; the wait is counted from this loss, not from the first.
        assertEquals(
            UnhealthySessionAction.WAIT,
            health.unhealthy(nowMs = 141_000, background = false, returnedFromBackground = false),
        )
        assertEquals(
            UnhealthySessionAction.WAIT,
            health.unhealthy(nowMs = 185_000, background = false, returnedFromBackground = false),
        )
        assertEquals(
            UnhealthySessionAction.CLOSE_LOST,
            health.unhealthy(nowMs = 186_000, background = false, returnedFromBackground = false),
        )
    }

    @Test
    fun sessionLostInTheBackgroundIsClosedAtOnceForAFreshOne() {
        val health = health()
        health.attach(nowMs = 0)
        health.healthy()

        val background =
            health.unhealthy(nowMs = 100_000, background = true, returnedFromBackground = false)
        assertEquals(UnhealthySessionAction.CLOSE_BACKGROUND, background)
        assertEquals("background-native-disconnect", background.closeReason)
        assertTrue(background.notifyFlutter)

        val returned =
            health.unhealthy(nowMs = 100_000, background = false, returnedFromBackground = true)
        assertEquals(UnhealthySessionAction.CLOSE_AFTER_BACKGROUND, returned)
        assertEquals("foreground-unhealthy", returned.closeReason)
        assertTrue(returned.notifyFlutter)
    }

    @Test
    fun appLeavingTheScreenEndsTheWaitForAReconnect() {
        val health = health()
        health.attach(nowMs = 0)
        health.healthy()
        health.unhealthy(nowMs = 100_000, background = false, returnedFromBackground = false)

        assertEquals(
            UnhealthySessionAction.CLOSE_BACKGROUND,
            health.unhealthy(nowMs = 105_000, background = true, returnedFromBackground = false),
        )
    }

    @Test
    fun sessionNotYetRegisteredIsNotClosedDuringStartup() {
        val health = health()
        health.attach(nowMs = 1_000)

        assertEquals(
            UnhealthySessionAction.WAIT,
            health.unhealthy(nowMs = 10_999, background = true, returnedFromBackground = false),
        )
        assertFalse(health.waitingForReconnect)
        assertEquals(
            UnhealthySessionAction.CLOSE_BACKGROUND,
            health.unhealthy(nowMs = 11_000, background = true, returnedFromBackground = false),
        )
    }

    @Test
    fun wireGuardPeerAddressParserAcceptsOnlyNumericTargets() {
        assertNotNull(WireGuardController.parseNumericPeerAddress("10.0.77.3"))
        assertNotNull(WireGuardController.parseNumericPeerAddress("10.0.77.3:21118"))
        assertNotNull(WireGuardController.parseNumericPeerAddress("[2001:db8::1]:21118"))
        assertNull(WireGuardController.parseNumericPeerAddress("vpn-host.example:21118"))
        assertNull(WireGuardController.parseNumericPeerAddress("123456789"))
    }

    @Test
    fun tunnelOwnershipRequiresSuccessfulPendingClaim() {
        var claims = 0
        assertFalse(resolveTunnelOwnership(false, "office") {
            claims += 1
            true
        })
        assertFalse(resolveTunnelOwnership(true, "") {
            claims += 1
            true
        })
        assertFalse(resolveTunnelOwnership(true, "office") {
            claims += 1
            false
        })
        assertTrue(resolveTunnelOwnership(true, "office") {
            claims += 1
            true
        })
        assertEquals(2, claims)
    }

    @Test
    fun ownedTunnelTransfersOnlyToMatchingOwnedPendingAttach() {
        assertTrue(shouldTransferOwnedTunnel(true, "office", true, "office"))
        assertFalse(shouldTransferOwnedTunnel(true, "office", false, "office"))
        assertFalse(shouldTransferOwnedTunnel(true, "office", true, "other"))
        assertFalse(shouldTransferOwnedTunnel(false, "office", true, "office"))
    }
}
