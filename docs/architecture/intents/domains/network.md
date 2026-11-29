# Network

Part of [Bande Intents](../../intents.md). Main noun `connection`. Owner: `bande-system-intents`.
Work package D12.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `network.connection` | name~ text, kind enum, state `connected` `connecting` `disconnected`, addresses, router, dns list<text>, metered `yes` `no` `unknown`, sign_in_needed, known bool, security `open` `wep` `wpa2` `wpa3` `enterprise` `none` | name, kind, state, known |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `network.find` | `text`, `kind` (`wifi`, `ethernet`, `vpn`, `hotspot`), `known` | `read` |  | done | A |
| `network.get` | `connections`, `properties` | `read` |  | done | A |
| `network.connect`, `network.disconnect` | `connection` (a known one, not a hotspot) | `disrupt` | each other | done | A |
| `network.add` | `name`, `hidden`; the key is asked by the owner | `critical` | `network.remove` | ready | B |
| `network.remove` | `connection` | `critical` |  | ready | B |
| `network.start_hotspot`, `network.stop_hotspot` | the hotspot connection | `critical`; `disrupt` | each other | ready | B |
| `network.open_sign_in` | `connection` | `send` |  | ready | B |
| `network.import` | `file` (VPN) | `critical` | `network.remove` | ready | C |
| `network.update` | `connection`, `addresses`, `dns`, `automatic`, `metered` | `critical` | the earlier values | ready | C |

Phrases in Search: "connect {connection}", "disconnect {connection}".

A known connection is one NetworkManager has saved, and its token is NetworkManager's UUID of it;
an unknown one is a Wi-Fi network nearby, named by a digest of its SSID. `wep` is a Wi-Fi network
that still uses WEP, and `none` a wired connection or VPN without security of its own. Connecting
to a Wi-Fi network leaves the one it replaces disconnected after an undo, and the plan says so.

Addresses are this computer's own. A public address or a speed test needs someone else's server and
has no intent. Losing the connection an agent works over is said in the plan. Proxies are settings.
