# vita-driver-cli

The `vita` command: files, applications, input and screenshots on a modded PlayStation Vita that runs
[VitaCompanion](https://github.com/devnoname120/vitacompanion), over USB or Wi-Fi.

```sh
cargo install --locked vita-driver-cli
vita find                                  # consoles in the local network
vita --target 192.168.1.20 status
vita put save.zip ux0:data/
vita screenshot
vita crash                                 # explain the newest crash dump
```

`vita doctor` finds out why a console does not connect. On Linux, the USB port also needs the udev rule that
`./install` of the [vita-driver repository](https://github.com/MattFor/vita-driver) adds.

Part of [vita-driver](https://github.com/MattFor/vita-driver). Not affiliated with or endorsed by Sony.
