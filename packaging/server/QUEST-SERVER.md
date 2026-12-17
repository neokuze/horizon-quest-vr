# Horizon Quest server

The Horizon server (Minecraft Java 26.3, no Java needed) with Horizon Quest's VR relay: players in VR
show their head and hands to everyone else on the server.

## Files

- `horizon-server`: the server's manager (config, start, stop, backups).
- `horizon-engine`: the game itself, run without a window.

## Start

1. Prepare the game files from your own Minecraft 26.3 on your computer (the Horizon launcher, or
   `horizon-prepare --prepare`), then copy the prepared `26.3` folder to the server as `resources/`
   in the server folder. Nothing of Mojang's is included here.
2. In the server folder:

   ```sh
   ./horizon-server init --eula --world world --port 25565 --whitelist --player YourName --op YourName --yes
   ./horizon-server run
   ```

   `--eula` accepts Minecraft's EULA (https://aka.ms/MinecraftEULA) for your server.
3. Open TCP port 25565 in your firewall.

Every command and `server.toml` setting: https://github.com/neokuze/horizon-quest-vr/blob/vr/docs/hosting.md

## Paper instead

On a Paper 26.3 server, install `HorizonVR-<version>.jar` (from the same release) in `plugins/`
instead: it relays the VR players' head and hands the same way.
