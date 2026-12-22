# Shelly fixtures

Real device payloads taken from the test data of
[aioshelly](https://github.com/home-assistant-libs/aioshelly) (Apache-2.0),
the library Home Assistant uses for Shelly devices. MAC addresses and network
names were already anonymised there.

| Directory | Device | Files |
| --- | --- | --- |
| `mini1g4/` | Shelly 1 Mini Gen4 | `Shelly.GetDeviceInfo`, `GetConfig`, `GetStatus` results |
| `2pmg3/` | Shelly 2PM Gen3 in cover mode | `Shelly.GetStatus` result |
| `plus1pm/` | Shelly Plus 1PM (Gen2) | device info, config, status |
| `auth_challenge.json` | Shelly Plus 2PM | a full 401 response frame |

Replace or extend them with captures from your own devices
(`--record <dir>`, then see `<dir>/shelly.jsonl`). This repository is public:
first replace `lat`, `lon`, `ssid`, `mac`, addresses, server and user names.
