# The native command line

BouBou's command line comes as one folder with the program and the files it needs. There is one for a Mac with Apple silicon and one for Linux on x86-64. The folders are not on the releases page until [their distribution review](https://github.com/runboubou/boubou/issues/1167) is complete. Until then, [build one yourself](../packaging/qwen/README.md). For the desktop app, use the [download page](https://runboubou.com/download/).

## Install

1. Start with a checked, unpacked archive for your computer.
2. Move the unpacked folder to a fixed place. Replace `VERSION`, and on a Mac also replace `linux-x64` with `darwin-arm64`:

   ```sh
   folder=boubou-VERSION-linux-x64
   mkdir -p ~/.local/opt
   mv "$folder" ~/.local/opt/
   ln -sfn "$folder" ~/.local/opt/boubou
   ```

3. Put it first on your `PATH`. On a Mac, use `~/.zshrc` instead of `~/.bashrc`:

   ```sh
   echo 'export PATH="$HOME/.local/opt/boubou:$PATH"' >> ~/.bashrc
   ```

4. Open a new terminal. `type -a boubou` lists `~/.local/opt/boubou/boubou` first, and `boubou --version` prints the version.

Keep the files of the folder together. Do not link or copy the program alone, because it needs the files beside it.

Cron jobs, services and many scripts do not read `~/.bashrc` or `~/.zshrc`. Use the full path there, `~/.local/opt/boubou/boubou`. To stay on one version, use its own folder, such as `~/.local/opt/boubou-VERSION-linux-x64/boubou`. For systemd and launchd, see [Running Boubou as a service](service.md).

## Update or go back

BouBou's command line never looks for a new version. Compare `boubou --version` with the newest version on the [releases page](https://github.com/runboubou/boubou/releases). To update, repeat steps 1 and 2 with the new version. The old folder stays until you delete it.

To go back to a version whose folder you still have:

```sh
ln -sfn boubou-VERSION-linux-x64 ~/.local/opt/boubou
```

Another version can need a newer runner or model. It downloads only what is missing and keeps the old files, so run your command once without `--offline`. **For a service, do that before you start it again:** with `--offline` it cannot download them and would fail at every start. Stop the service and run its command in a terminal without `--offline`. Wait for its `Ready.` line, stop it with Ctrl+C, then start the service.

## Remove

First change services and scripts that use it. Then delete the `PATH` line and all versions:

```sh
rm -r ~/.local/opt/boubou ~/.local/opt/boubou-*
```

This keeps your models and voices:

- **Models, the voice runner and the service key** are in the cache folder: `~/.cache/boubou` on Linux (or `$XDG_CACHE_HOME/boubou`) and `~/Library/Caches/boubou` on a Mac, unless you set `BOUBOU_HOME` or `--cache-dir`. Delete it to free that space.
- **Cloned voices** are in `~/.local/share/boubou` on Linux (or `$XDG_DATA_HOME/boubou`) and `~/Library/Application Support/boubou` on a Mac, unless you chose another folder.

## The retired npm package

The `boubou` package on npm gets no new versions. The last one is 0.1.0-beta.22. The native command line uses the same models and voices. To remove the npm copy, with the updates it keeps in the cache folder (`~/Library/Caches/boubou/npm` on a Mac):

```sh
npm uninstall --global boubou
rm -rf ~/.cache/boubou/npm
```
