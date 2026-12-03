package io.github.rustadministrator.rustadmin

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import ffi.FFI

/** The transports of a network, as far as the traffic statistics need them. */
internal data class NetworkTransports(
    val wifi: Boolean = false,
    val cellular: Boolean = false,
    val ethernet: Boolean = false,
    val vpn: Boolean = false,
)

/** The network kinds of the traffic statistics, as the native side numbers them. */
internal object NetworkKind {
    const val WIFI = 1
    const val MOBILE = 2
    const val OTHER = 3
}

/**
 * The kind of the default network. Wi-Fi and Ethernet count as Wi-Fi, which a data plan does
 * not charge. A VPN counts as the network under it: [underlying] are the other networks that
 * carry internet traffic, and Wi-Fi wins when there are both, as the system prefers it.
 */
internal fun networkKindOf(
    default: NetworkTransports?,
    underlying: List<NetworkTransports> = emptyList(),
): Int {
    if (default == null) return NetworkKind.OTHER
    if (default.wifi || default.ethernet) return NetworkKind.WIFI
    if (default.cellular) return NetworkKind.MOBILE
    if (default.vpn) {
        val carriers = underlying.filter { !it.vpn }
        if (carriers.any { it.wifi || it.ethernet }) return NetworkKind.WIFI
        if (carriers.any { it.cellular }) return NetworkKind.MOBILE
    }
    return NetworkKind.OTHER
}

/**
 * Tells the native side which network the phone uses, so that the traffic statistics count
 * Wi-Fi and mobile data apart. The callback runs only when the default network changes.
 */
internal object NetworkKindMonitor {
    private const val LOG_TAG = "RustAdmin/NetworkKind"
    private var registered = false
    private var reported = 0

    fun start(context: Context) {
        if (registered) return
        val connectivity =
            context.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
                ?: return
        try {
            connectivity.registerDefaultNetworkCallback(
                object : ConnectivityManager.NetworkCallback() {
                    override fun onCapabilitiesChanged(
                        network: Network,
                        capabilities: NetworkCapabilities,
                    ) {
                        report(
                            networkKindOf(
                                transportsOf(capabilities),
                                underlyingNetworks(connectivity, network),
                            ),
                        )
                    }

                    override fun onLost(network: Network) {
                        report(NetworkKind.OTHER)
                    }
                },
            )
            registered = true
        } catch (error: RuntimeException) {
            AndroidDiagnosticLog.error(LOG_TAG, "Cannot watch the default network", error)
        }
    }

    private fun report(kind: Int) {
        if (kind == reported) return
        reported = kind
        try {
            FFI.setNetworkKind(kind)
        } catch (error: UnsatisfiedLinkError) {
            AndroidDiagnosticLog.warn(LOG_TAG, "Native library is not loaded: $error")
        }
    }

    private fun transportsOf(capabilities: NetworkCapabilities) = NetworkTransports(
        wifi = capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI),
        cellular = capabilities.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR),
        ethernet = capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET),
        vpn = capabilities.hasTransport(NetworkCapabilities.TRANSPORT_VPN),
    )

    @Suppress("DEPRECATION")
    private fun underlyingNetworks(
        connectivity: ConnectivityManager,
        default: Network,
    ): List<NetworkTransports> {
        return connectivity.allNetworks
            .filter { it != default }
            .mapNotNull { network ->
                val capabilities = connectivity.getNetworkCapabilities(network) ?: return@mapNotNull null
                if (!capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)) {
                    return@mapNotNull null
                }
                transportsOf(capabilities)
            }
    }
}
