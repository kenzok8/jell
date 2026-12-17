# LuCI Listening Ports

`luci-mod-listening-ports` adds a status page to LuCI that shows the network sockets currently listening on the router. It separates IPv4 and IPv6 entries and sorts each table by port number.

## What it shows

The page runs `netstat -peanut` and displays entries in the `LISTEN` state. Each table includes the protocol, local address, foreign address, state, and PID/program name. The page is available at **Status → Listening Ports** (`admin/status/ports`).

![Listening Ports page](.github/images/screenshot.png)

## Requirements

- OpenWrt with LuCI (`luci-base`)
- `bash`
- `netstat` available at `/bin/netstat`

The package declares `luci-base` and `bash` as dependencies. The LuCI ACL installed by the package grants the page permission to execute the `netstat -peanut` command.

## Install

Build and install this package through an OpenWrt package feed. For example, add this repository as a feed, update the feed, select `luci-mod-listening-ports` in the OpenWrt build configuration, then build and install the package on the router. After installation, refresh LuCI or sign in again if the menu entry does not appear.

## License

Apache License 2.0. See [LICENSE](LICENSE).
