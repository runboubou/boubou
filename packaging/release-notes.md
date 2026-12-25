## Command line without Node.js

`npx boubou` works as before. The archives below hold the same program for people without Node.js. An archive copy does not say when a newer version exists. [Moving from npm to the native command line](https://github.com/runboubou/boubou/blob/main/docs/native.md) shows how to install it for good, update it and go back.

### Mac with Apple silicon

Download, check and unpack it in Terminal:

```sh
curl -fLO https://github.com/runboubou/boubou/releases/download/vVERSION/boubou-VERSION-darwin-arm64.tar.gz
curl -fLO https://github.com/runboubou/boubou/releases/download/vVERSION/boubou-VERSION-darwin-arm64.tar.gz.sha256
shasum -a 256 -c boubou-VERSION-darwin-arm64.tar.gz.sha256 && tar -xzf boubou-VERSION-darwin-arm64.tar.gz
```

Then start it. Keep the files of the folder together:

```sh
./boubou-VERSION-darwin-arm64/boubou --version
```

**The Mac program is not signed with an Apple Developer ID, and Apple has not checked it.** After a download with `curl`, as above, it starts without a question. A browser marks its downloads. macOS may then refuse to open the program, because Apple could not verify that it is free of malware. Safari usually also turns the download into a `.tar` file, which the check does not accept, so use the `curl` commands instead of Safari. If you used another browser, check and unpack the file as above, then remove the mark from this folder only:

```sh
xattr -dr com.apple.quarantine boubou-VERSION-darwin-arm64
```

Leave Gatekeeper on. Nothing here needs it switched off.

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

## With npm 12

BouBou 0.1.0-beta.22 and older cannot update themselves with npm 12. Run `npm install --global boubou@latest` once, or `npx boubou@latest` if you use npx. Later versions update themselves again.
