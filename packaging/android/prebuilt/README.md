# Prebuilt exporter bundle

`horizon-exporters.zip` is the exporter bundle `build_apk.sh` packages into the APK
(`assets/horizon-exporters.zip`). It is compiled on a machine that holds the pinned Minecraft jars
(`horizon-prepare compile-exporters`), which GitHub's runners don't have, so the release workflow
(`.github/workflows/quest-release.yml`) uses this copy through `HORIZON_EXPORTERS_ZIP`.

It holds only Horizon's own classes (`dev/horizonlab/parity`), their manifest, the sources the
bundle key is checked against and `research-lock.json`: nothing of Mojang's.

Rebuild it whenever the exporters (`mods/horizon/src/test/java/dev/horizonlab/parity`) or
`research-lock.json` change: run a local `packaging/android/build_apk.sh` without
`HORIZON_EXPORTERS_ZIP` and copy `target/android/horizon-exporters.zip` here.
