# Moving from npm to the native command line

BouBou's command line also comes as an archive that needs no Node.js. This page shows how to move to that native copy, and back. You can also keep both: `npx boubou` and `npm install --global boubou` work as before.

Archives are attached to releases after 0.1.0-beta.22. Look for your computer's archive under **Assets** on the [releases page](https://github.com/runboubou/boubou/releases). If there is none, keep using npm.

The two copies have separate programs. Updating or removing one leaves the other alone. They share everything else:

- **Models, the voice runner and the service key** are in the cache folder: `~/.cache/boubou` on Linux (or `$XDG_CACHE_HOME/boubou`) and `~/Library/Caches/boubou` on a Mac. If you set `BOUBOU_HOME` or `--cache-dir`, use the same folder for both copies.
- **Cloned voices** are in `~/.local/share/boubou` on Linux (or `$XDG_DATA_HOME/boubou`) and `~/Library/Application Support/boubou` on a Mac, unless you chose another folder.

A copy with a different version can need a newer runner or model. It then downloads only what is missing and keeps the old files. So run your command once without `--offline` after you move or update.

## See which copy runs

```sh
type -a boubou
boubou --version
```

The shell runs the first `boubou` in the list. A native copy installed as below is `~/.local/opt/boubou/boubou`. The npm copy is in the `bin` folder of `npm prefix --global`. `npx boubou` always runs an npm copy, even when a native one is installed.

## Install the native copy

1. On the [releases page](https://github.com/runboubou/boubou/releases), follow the steps for your computer in the release's notes. They download, check and unpack the archive, and say what your computer needs. On a Mac, they also say what to know about its signature.
2. In the same terminal, move the unpacked folder to a fixed place. Replace `VERSION`, and on a Mac also replace `linux-x64` with `darwin-arm64`:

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

4. Open a new terminal and [see which copy runs](#see-which-copy-runs).

Keep the files of the folder together. Do not link or copy the program alone, because it needs the files beside it.

On a Mac, the `.command` files beside your cloned voices start the kind of copy that ran last. Run `boubou voices` once after you move.

## Replace npx in scripts

Write `boubou` instead of `npx boubou`, `npx --yes boubou` or `npx boubou@beta`. In the same version, commands, options, `--json` output, the output of `boubou list` and the exit statuses of failed commands are the same. Other text can differ, because the commands that it suggests start with `boubou` instead of `npx boubou@beta`.

Cron jobs, services and many scripts do not read `~/.bashrc` or `~/.zshrc`. Use the full path there:

```sh
~/.local/opt/boubou/boubou list
```

To stay on one version, use its own folder, such as `~/.local/opt/boubou-VERSION-linux-x64/boubou`. For systemd and launchd, see [Running Boubou as a service](service.md).

## Update

The npm copy looks for a new version itself. In a terminal it asks before it updates, and without one, as in a script, it updates at once. It never does this for a service or with `--offline`. If it says that it could not update, run `npm install --global boubou@latest`, or `npx boubou@latest` if you use npx.

**The native copy says nothing about new versions.** Compare `boubou --version` with the newest version on the [releases page](https://github.com/runboubou/boubou/releases). To update, repeat [steps 1 and 2](#install-the-native-copy) with the new version. The old folder stays until you delete it. If the new version's folder is already there, use the first command under [Go back](#go-back) instead, or delete that folder first to install it again.

**Services need one more step after you update either copy or go back.** The other version can need files that you do not have, and a service with `--offline` cannot download them, so it would fail at every start. Stop the service and run its command once in a terminal without `--offline`. Wait for its `Ready.` line, stop it with Ctrl+C, then start the service.

## Go back

To an earlier native version whose folder you still have:

```sh
ln -sfn boubou-VERSION-linux-x64 ~/.local/opt/boubou
```

To npm: delete the `PATH` line from `~/.bashrc` or `~/.zshrc`, open a new terminal, and run this if the npm copy is not installed:

```sh
npm install --global boubou
```

Your models and voices are still there. For services, also follow the last step under [Update](#update).

## Remove a copy

First change services and scripts that use it.

The native copy, with all its versions (delete the `PATH` line too):

```sh
rm -r ~/.local/opt/boubou ~/.local/opt/boubou-*
```

The npm copy, with the updates that it keeps in the cache folder (`~/Library/Caches/boubou/npm` on a Mac):

```sh
npm uninstall --global boubou
rm -rf ~/.cache/boubou/npm
```

Neither removes models or voices. To free that space too, remove both copies, then delete the cache folder.
