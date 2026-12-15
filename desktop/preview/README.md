# BouBou desktop preview

Open [index.html](index.html) **from this checkout** in your browser. Keep the directory structure so the [BouBou artwork](../../assets/boubou-logo.png) resolves. No build, local server, account, microphone or model required.

```sh
git clone --branch design/desktop-install --single-branch https://github.com/runboubou/boubou.git boubou-preview
```

Try **T → Get BouBou → Download → Open → Run in background**. When Mara is ready, press **T**, type **Wait here.** and send. Use **Play again** to see a later launch. In **More situations** try a blocked download, a new save, the background menu and a second, text-only app.

![First Talk with a companion at a lakeside lookout](screens/first.png)

The navigation, device switch, captions below the scene and arrows belong to the preview. In the product the game owns its controls, the website owns the download and the operating system owns the installer. The drawings and sample values here illustrate the design. They make no compatibility, size, performance or availability claim.

| Reference view | What to check |
| --- | --- |
| [Player page](screens/download.png) | One primary download, total transfer and disk space, and a way to reopen the installed app. |
| [Windows](screens/windows.png) · [Mac](screens/mac.png) | Pause, close and reopen setup. Keep verified progress and respect the login preference. |
| [Back in the game](screens/ready.png) | Reveal the available bindings once. Never focus a text field without player input. |
| [Menu](screens/menu.png) · [Repair](screens/repair.png) | One local status and an action that preserves the game and healthy files. |

## Reproduce a state

The fragment selects a platform and scene, for example `#windows/invite`, `#windows/ready`, `#mac/setup` or `#mac/menu`. Add `?still` before the fragment to freeze automatic progress for a screenshot. Other situations can be selected from the menu and shared by copying the address. **Restart** resets the preview.

Timing, downloads, permission decisions and replies are simulated. The Windows hold control uses a deliberate press as a stand-in for speech. Try cancelling with Escape or switching away. The Mac example starts with typing. The preview does not modify login preferences, open a real installer or connect to an app.

## Test the message example

**Mailbox example** displays the synthetic [v1 exchange](index.html#L96-L108) used for the pending message, ready capabilities and first request. The [Rust test](../../tests/desktop_preview.rs) reads that example with the repository’s [actual parser](../../src/link/protocol.rs) and checks the message relationships.

```sh
cargo test --locked --test desktop_preview
```

Run the test on a [supported development host](../../CONTRIBUTING.md). It checks the wire example. Proving same-session promotion, user intent and recovery takes both a running host and the signed desktop candidate. See the [mailbox contract](../../docs/link.md) and [Windows release gates](https://github.com/runboubou/boubou/issues/181).

Keep this reference on its design branch. Implement the visuals with native controls. Do not distribute these files in the installer.
