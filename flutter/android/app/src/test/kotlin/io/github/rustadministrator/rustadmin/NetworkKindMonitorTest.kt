package io.github.rustadministrator.rustadmin

import org.junit.Assert.assertEquals
import org.junit.Test

class NetworkKindMonitorTest {
    private val wifi = NetworkTransports(wifi = true)
    private val cellular = NetworkTransports(cellular = true)
    private val ethernet = NetworkTransports(ethernet = true)
    private val vpn = NetworkTransports(vpn = true)

    @Test
    fun theDefaultNetworkGivesTheKind() {
        assertEquals(NetworkKind.WIFI, networkKindOf(wifi))
        assertEquals(NetworkKind.WIFI, networkKindOf(ethernet))
        assertEquals(NetworkKind.MOBILE, networkKindOf(cellular))
        assertEquals(NetworkKind.OTHER, networkKindOf(NetworkTransports()))
        assertEquals(NetworkKind.OTHER, networkKindOf(null))
    }

    /** A VPN that reports the transport under it is that transport. */
    @Test
    fun aVpnThatShowsItsTransportCountsAsIt() {
        assertEquals(NetworkKind.MOBILE, networkKindOf(NetworkTransports(vpn = true, cellular = true)))
        assertEquals(NetworkKind.WIFI, networkKindOf(NetworkTransports(vpn = true, wifi = true)))
    }

    /** A VPN that hides it counts as the network that carries it; Wi-Fi when both are up. */
    @Test
    fun aVpnCountsAsTheNetworkUnderIt() {
        assertEquals(NetworkKind.MOBILE, networkKindOf(vpn, listOf(cellular)))
        assertEquals(NetworkKind.WIFI, networkKindOf(vpn, listOf(cellular, wifi)))
        assertEquals(NetworkKind.OTHER, networkKindOf(vpn, listOf(vpn)))
        assertEquals(NetworkKind.OTHER, networkKindOf(vpn))
    }
}
