# Check a standalone CLI archive

These commands are for release testing while distribution review is pending. CI uses local files in place of the download URLs.

### Mac with Apple silicon

In Terminal, start in an empty directory. If you downloaded both files in a browser, skip the two `curl` commands. If Safari unpacked the archive automatically, use `curl` to get the original `.tar.gz` file.

```sh
curl -fLO https://github.com/runboubou/boubou/releases/download/vVERSION/boubou-VERSION-darwin-arm64.tar.gz
curl -fLO https://github.com/runboubou/boubou/releases/download/vVERSION/boubou-VERSION-darwin-arm64.tar.gz.sha256
shasum -a 256 -c boubou-VERSION-darwin-arm64.tar.gz.sha256 && tar -xzf boubou-VERSION-darwin-arm64.tar.gz
```

**Browser downloads only.** This build has no Developer ID signature. macOS may show “boubou” Not Opened because Apple could not verify it. Once the checksum passes, remove the download mark from the extracted folder before the first launch. Leave Gatekeeper on. Skip this step for `curl`.

```sh
xattr -dr com.apple.quarantine boubou-VERSION-darwin-arm64
```

Start the program. Keep the files of the folder together.

```sh
./boubou-VERSION-darwin-arm64/boubou --version
```

### Linux on x86-64

It needs glibc 2.39 or newer, as in Ubuntu 24.04, and the ALSA library `libasound.so.2`.

```sh
curl -fLO https://github.com/runboubou/boubou/releases/download/vVERSION/boubou-VERSION-linux-x64.tar.gz
curl -fLO https://github.com/runboubou/boubou/releases/download/vVERSION/boubou-VERSION-linux-x64.tar.gz.sha256
sha256sum -c boubou-VERSION-linux-x64.tar.gz.sha256 && tar -xzf boubou-VERSION-linux-x64.tar.gz
```

```sh
./boubou-VERSION-linux-x64/boubou --version
```
