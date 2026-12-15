const $ = selector => document.querySelector(selector);
const stage = $('#stage');
const exchange = JSON.parse($('#exchange').textContent);
const hello = exchange[0];
const [pending, connected] = exchange.filter(message => message.t === 'welcome');
const firstTurn = exchange.find(message => message.t === 'turn');
const reply = exchange.find(message => message.t === 'say');
const logo = '<img class="mark" src="../../assets/boubou-logo.png" alt="">';
const choices = [...document.querySelectorAll('nav button')].map(button => button.dataset.goto);
const button = (step, text, style = 'primary') => `<button class="${style}" data-goto="${step}">${text}</button>`;
const action = (name, text, style = 'quiet') => `<button class="${style}" data-action="${name}">${text}</button>`;
const key = text => `<kbd>${text}</kbd>`;
const talk = () => button('type', `${key('T')} Talk`, 'hud');
const icon = path => `<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${path}</svg>`;
const download = icon('<path d="M12 3v12m-5-5 5 5 5-5M4 16v4h16v-4"/>');
const tick = icon('<path d="m4 13 5 5L20 6"/>');
const file = icon('<path d="M5 3h9l5 5v13H5zM14 3v6h5M9 14h6m-6 3h4"/>');
let mac, scene, currentStep, timer;
let progress, voice, autoStart, kept, playerLine;
let phase, hidden, paused, returning, micDenied;
let attention, beforeTyping;
const still = new URLSearchParams(location.search).has('still');

function reset(isMac) {
  mac = isMac;
  voice = !mac;
  autoStart = !mac;
  kept = false;
  playerLine = firstTurn.input;
  progress = 42;
  phase = 'setup';
  paused = hidden = returning = micDenied = false;
  attention = null;
  beforeTyping = 'ready';
}

function game(content, controls = '') {
  return `<div class="game">${content}${controls && `<div class="commands">${controls}</div>`}</div>`;
}

function site(opened = false) {
  const name = mac ? 'macOS' : 'Windows';
  const installer = mac ? 'BouBou.dmg' : 'BouBou-Setup.exe';
  return `<div class="site">
    ${logo}
    <h3>${opened ? 'Open your download' : 'Talk in your game'}</h3>
    <p>${opened ? (mac ? 'Drag BouBou to Applications, then open it there.' : 'Open BouBou-Setup.exe from Downloads. You can return to your game while BouBou gets ready.') :
      'BouBou runs conversations on your computer. Set it up once and play offline.'}</p>
    ${opened ? action('open', `${file} ${installer} <span>Open ↗</span>`, 'file') :
      button('opened', download + ` Download for ${name}`)}
    ${opened ? '' : `<div class="requirements">${mac ? 'Apple silicon · macOS 15 or later' : 'Windows 11 x64 · NVIDIA GPU with 8 GB+ video memory'}<br>
      English · ${size()} GB total download · ${mac ? 13 : 14} GB free for setup</div>
      <div class="files">
        <button class="text" data-os="${mac ? 'windows' : 'mac'}">Switch to ${mac ? 'Windows' : 'macOS'}</button>
        ${button('details', 'File details', 'text')}
      </div>`}
    <div class="existing">Already installed? ${openHint()}</div>
  </div>`;
}

function size() { return mac ? 6.5 : 5.8; }
function openHint() { return `Open BouBou from ${mac ? 'Applications' : 'the Start menu'}.`; }

function windowBox(title, body, controls = '', detail = '') {
  return `<div class="window">
    <div class="bar">
      ${mac ? action('hide', '<span></span><span></span><span></span>', 'lights') : `${logo} BouBou`}
      ${mac ? '<span>BouBou</span>' : action('hide', '×', 'close')}
    </div>
    <div class="sheet">
      <div class="eyebrow">${detail || (mac ? 'Apple M3 Pro · 36 GB' : 'NVIDIA GeForce RTX 4070 · 12 GB')}</div>
      <h3>${title}</h3>${body}
      ${controls && `<div class="actions">${controls}</div>`}
    </div>
  </div>`;
}

function desktop(content) {
  return `<div class="desktop">${content}
    <div class="taskbar">${button('menu', logo + '<span>BouBou</span>', 'tray')}<span>19:42</span></div>
  </div>`;
}

function preparing() {
  const title = paused ? 'Download paused' : {
    check: 'Checking your computer', setup: 'Getting ready', verify: 'Checking the files', test: 'Trying a local reply'
  }[phase];
  const transferring = phase === 'setup';
  const msg = {
    check: 'Checking compatibility and free space before downloading.',
    setup: paused ? 'Your progress is saved. Resume whenever you like.' : 'You can keep playing. Your game will let you know when you can talk.',
    verify: 'Checking that each file arrived intact.',
    test: 'One silent check. Your microphone stays off.'
  }[phase];
  return windowBox(title, `<p>${msg}</p>
    <div class="progress">
      <progress aria-label="${title}" max="100" ${transferring ? `value="${progress}"` : ''}></progress>
      <div class="numbers">${transferring ? `${amount()}<span>${progress}%</span>` : title + '…'}</div>
    </div>
    <label class="settings"><input type="checkbox" id="login" ${autoStart ? 'checked' : ''}>
      ${mac ? 'Open at login' : 'Start with Windows'}</label>`,
    (transferring ? action('pause', paused ? 'Resume' : 'Pause', 'secondary') : '') +
    action('hide', 'Run in background', 'secondary'));
}

function amount() {
  return `${(progress * size() / 100).toFixed(2)} of ${size()} GB`;
}

function menu() {
  const login = mac ? 'Open at Login' : 'Start with Windows';
  const busy = hidden || attention;
  const summary = attention ? 'Setup needs attention' : hidden ? (paused ? 'Download paused' : 'Setup in progress') : 'Waiting for a game';
  return `<div class="menu">
    <div class="summary">${logo}<div><strong>BouBou</strong><small>${summary}</small></div></div>
    ${button(attention || (hidden ? 'setup' : 'done'), busy ? 'Show setup' : 'Show status', 'item')}
    ${mac || busy ? '' : action('voice', 'Voice input' + (voice ? tick : ''), 'item')}
    <hr>
    <button data-action="login" aria-pressed="${autoStart}" class="item">${login} ${autoStart ? tick : ''}</button>
    ${busy ? '' : `${button('reports', 'Open reports folder', 'item')}
    ${button('notices', 'Licenses', 'item')}
    ${button('updates', 'Check for updates', 'item')}
    ${mac ? button('remove', 'Remove downloaded files…', 'item') : ''}`}
    <hr>${button('reopen', 'Quit BouBou', 'item')}
  </div>`;
}

function comparison() {
  const before = mac ? '<code>npx boubou@beta</code><p>Paste in Terminal, then choose a voice.</p>' : '<strong>Coming soon</strong><p>The website points to GitHub and Discord.</p>';
  return `<div class="compare">
    <article><small>Current website</small><div>${logo}<h3>Get started</h3>${before}</div></article>
    <article><small>Proposed player page</small><div>${logo}<h3>Talk in your game</h3>
      ${button('web', download + ` Download for ${mac ? 'macOS' : 'Windows'}`)}
      <p>Open one file. Keep playing while it gets ready.</p></div></article>
  </div>`;
}

// Navigation and the notes sit outside the product. Each scene also has a direct URL.
function screen(id) {
  const person = hello.name;
  const place = mac ? 'menu bar' : 'system tray';
  const speak = voice && connected.voice ? action('hold', `${key('Right Ctrl')} Hold to speak`, 'hud hold') : '';
  const recheck = action('check', 'Check again', 'primary');
  const problem = (title, body, control, reason) =>
    [3, title, reason, desktop(windowBox(title, `<p>${body}</p>`, control, 'BouBou setup'))];

  switch (id) {
    case 'play':
      return [0, 'Play before you install', 'Try Talk, or press T. The game works without BouBou. A quiet screen is a valid end to this journey.',
        game('', button(returning ? 'reopen' : 'invite', `${key('T')} Talk to ${person}`, 'hud'))];
    case 'invite':
      return [1, 'Only when you ask', 'Get BouBou opens the website. This single-player example pauses safely first. Closing keeps the game as it was.',
        game(`<div class="prompt">
          <h3>Talk to ${person}</h3>
          <p>BouBou lets you chat with ${person} on this computer. Everything else works without it.</p>
          <div class="actions">${button('web', 'Get BouBou ↗')}${button('play', 'Close', 'secondary')}</div>
          <small>Get BouBou opens your browser.<br>Already installed? ${openHint()}</small>
        </div>`)];
    case 'web':
      return [2, 'One download for this computer', 'Preview of a qualified release. The real site must show tested requirements, publisher, size and verification details before enabling a download.', site()];
    case 'details':
      return [2, 'Verify the download', 'Release metadata comes from the published, signed inventory. This preview has no release to verify.',
        `<div class="site"><div class="verification"><h3>${mac ? 'BouBou.dmg' : 'BouBou-Setup.exe'}</h3>
        <p>Publisher · Shown on release<br>Version · Preview only</p>
        <code>SHA-256 · Available with the signed file</code>${button('web', 'Back to download', 'text')}</div></div>`];
    case 'mobile':
      return [2, 'Continue on the computer you play on', 'One short public address. No phone installer, account, QR pairing or transfer of game data.',
        `<div class="site">${logo}<h3>Playing on a computer?</h3>
          <p>Open this address on the computer you play on to get BouBou.</p>
          <strong>runboubou.com/play</strong></div>`];
    case 'unavailable':
      return [2, 'Before qualification', 'A missing qualified release cannot fall back to an unsigned file, a CLI or a different operating system.',
        `<div class="site">${logo}<h3>Talk isn’t available yet</h3>
          <p>We’re still testing BouBou for ${mac ? 'Mac' : 'Windows'}. You can keep playing without it.</p></div>`];
    case 'opened':
      return [2, 'Open once', 'The file row stands in for the browser’s Downloads list. The page cannot open a program or tell whether installation succeeded.', site(true)];
    case 'move':
      return problem('Move BouBou to Applications', 'Drag BouBou into Applications, eject the disk image, then open BouBou from Applications.', action('check', 'Open from Applications', 'primary'), 'A mounted image is temporary. This review action simulates reopening the moved app. No large downloads start on the disk image.');
    case 'setup':
      return [3, 'Automatic setup', 'Time is compressed. The app checks fit, downloads missing files, verifies them and tests a reply without sound. Try Pause or Run in background.', desktop(preparing())];
    case 'waiting':
      return [4, 'Stay in this save', 'The player resumed the game. Only the desktop app shows bytes. Press T for status. Waiting inputs never become turns.',
        game(`<div class="hint">${paused ? 'Download paused. Open BouBou to resume.' : pending.error.fix}</div>`, button('status', `${key('T')} Talk`, 'hud'))];
    case 'status':
      return [4, 'Check without starting over', 'Talk shows the current state. No second installation prompt and no queued input.',
        game(`<div class="prompt"><h3>${paused ? 'Download paused' : 'Getting ready'}</h3><p>${paused ? openHint() + ' Resume whenever you like.' : 'You can keep playing. We’ll let you know when you can talk.'}</p>${button('waiting', 'Close')}</div>`)];
    case 'paused':
      return [4, 'The player keeps control', 'Even if setup finishes now, keep the link alive. Never resume the game, deliver a line or open the microphone while paused.',
        game(`<div class="prompt compact"><h3>Paused</h3>${button('ready', 'Resume game')}</div>`)];
    case 'switched':
      return [4, 'A different save is open', 'A late result from the old save has no effect. Reuse verified files only. A new request starts a fresh conversation.',
        game('', button('ready', `${key('T')} Talk in this save`, 'hud'))];
    case 'done':
      return [4, 'Ready on this computer', 'The desktop window can close quietly. Back to game simulates the player switching back. The app never brings a game forward.',
        desktop(windowBox('BouBou is ready', `<p>Return to your game to talk. You’ll find BouBou in the ${place}.</p>`,
          button('ready', 'Back to game', 'secondary'), 'Local files verified'))];
    case 'ready':
      return [5, 'Ready without a reload', 'Use T to try a typed turn. This preview simulates speech without a microphone. The first hint waits for the player and appears once.',
        game('', `<div class="notice"><span>${person} is ready.</span>${talk()}${speak}</div>`)];
    case 'type':
      return [5, 'Type a request', 'Try “Wait here.” The host handles the action. The preview uses a fixed reply and discards text on navigation.',
        game(`<form class="composer"><label for="line">Talk to ${person}</label><div>
          <input autocomplete="off" maxlength="120" id="line" placeholder="${firstTurn.input}" required>
          <button class="primary">Send</button></div><small>Esc to cancel</small></form>`)];
    case 'answer':
      return [5, 'First useful reply', 'A successful connection is only part of the test. Confirm the requested action happens exactly once and its reply is understandable.',
        game(`<div class="dialogue"><span id="said"></span><p><b>${person}</b> <span id="reply"></span></p></div>`, talk())];
    case 'return':
      return [6, 'Next time, even offline', 'Launch the game normally. With background launch enabled, a returning player gets no prompt or repeated hint. Talk is still available.',
        game('', talk() + speak)];
    case 'other':
      return [5, 'A second app, the same installation', 'An offline field guide can offer typing alone. It owns its content, can offer zero actions, and does not ask for a microphone or another download.',
        `<div class="guide"><small>Field guide &nbsp; / &nbsp; Offline</small><h3>At the lakeshore</h3><p>Why is the water still at dawn?</p>
        ${button('explained', 'Ask the guide')}</div>`];
    case 'explained':
      return [5, 'An answer, without an action', 'This synthetic text-only example uses the same verified files. It gets no conversation, memory or tools from the previous app.',
        `<div class="guide"><small>Field guide &nbsp; / &nbsp; Offline</small><h3>At the lakeshore</h3><p>Cool air near the water often means less wind. A light breeze is enough to break the reflection.</p>${button('other', 'Back to the guide', 'secondary')}</div>`];
    case 'reopen':
      return [1, 'Reopen without reinstalling', 'The game cannot distinguish Quit from a missing app. This example has a previous successful connection. It remembers that locally and respects Quit.',
        game(`<div class="prompt"><h3>Open BouBou to talk</h3><p>${openHint()} You can stay in this save.</p>
          <div class="actions">${button('play', 'Close')}${button('web', 'Get BouBou ↗', 'secondary')}</div></div>`)];
    case 'unsupported':
      return problem('This computer can’t run Talk yet', mac ?
        'Talk needs an Apple silicon Mac with macOS 15 or later. You can still play.' :
        'This PC has 6 GB of video memory. Talk needs an NVIDIA card with at least 8 GB. You can still play.',
        button('play', 'Close'), 'Stop before the large download. The core game stays available. Never switch to a cloud service.');
    case 'driver':
      return problem('Update your graphics driver', 'Install the latest supported NVIDIA driver, then check again. No game files will change.', recheck, 'In the installed app, name the exact minimum from the release and link to the vendor. The preview simulates a successful recheck.');
    case 'space':
      return problem('Free up 3.2 GB', `Make room on ${mac ? 'your startup disk' : 'drive C'} to finish. Your progress is saved.`, recheck, 'Check space for unpacking and the last working copy. No automatic deletion of a player’s files.');
    case 'offline':
      return problem('Waiting for a connection', `${amount()} downloaded. BouBou resumes when you’re back online. You can keep playing.`, action('resume', 'Retry now', 'primary'), 'Simulate reconnecting. Keep verified pieces and recheck the object before resuming. A working offline install stays usable.');
    case 'repair':
      return problem('A voice file needs repair', 'Download 6.2 MB again to replace the damaged file. Your saves won’t change.', action('repair', 'Repair', 'primary'), 'Repair only the affected download unit. If repair fails, keep the last healthy version available.');
    case 'mic':
      return [5, 'Typing still works', 'Do not loop a permission prompt. The player can restore voice from the desktop menu or keep typing.',
        game(`<div class="hint">Microphone unavailable. Press ${key('T')} to type.</div>`, talk())];
    case 'budget':
      return [4, 'Leave room for the game', 'Release model memory. Retry only after a new fit check and do not replay a request.',
        game(`<div class="prompt"><h3>Talk is taking a break</h3><p>Your game needs more memory. Close other apps and try again when you’re ready.</p><div class="actions">${button('ready', 'Try again')}${button('play', 'Close', 'secondary')}</div></div>`)];
    case 'menu':
      return [6, mac ? 'Menu bar' : 'System tray', 'The background app stays idle between sessions. Use the menu or reopen the app to check progress. Quit leaves the game running.', desktop(menu())];
    case 'login':
      return problem('Open at Login is off', 'To start BouBou when you sign in, allow it in System Settings under Login Items.', button('menu', 'Done'), 'This optional state mirrors a macOS login item that needs approval. Respect a refusal. Manual launch still works.');
    case 'voice':
      return problem('Voice input is off', 'You can still type. To speak, allow microphone access for desktop apps in Windows Settings.',
        button('menu', 'Not now', 'secondary') + action('restore-mic', 'Open Settings', 'primary'), 'The preview simulates granting permission and returning. The game never shows a repeating prompt.');
    case 'linked':
      return problem('Updates can wait', 'We’ll check after you leave the game. You can keep playing offline.', button('return', 'Done'), 'Visible only after an explicit check. An active game blocks even a background update download.');
    case 'restored':
      return problem('The previous version is ready', 'The update didn’t finish. You can still talk and play offline.', button('menu', 'Done'), 'An interrupted or unhealthy candidate cannot replace the last working app, voice or models. No retry loop.');
    case 'updates':
      return problem('You’re up to date', 'Your local files are ready for offline play.', button('menu', 'Done'), 'An explicit check while idle. Background checks are quiet.');
    case 'reports':
      return problem('Reports on this computer', 'No reports here yet. BouBou doesn’t send them automatically.', button('menu', 'Close'), 'The real menu opens the local reports folder. This preview never accesses personal files.');
    case 'notices':
      return problem('Licenses', 'The installed app includes the original notices for its software, models and voices.', button('menu', 'Close'), 'Preview only. The released app must open the complete license inventory while offline.');
    case 'remove':
      return problem(mac ? 'Remove downloaded files?' : 'Uninstall BouBou?',
        mac ? 'This removes 7.8 GB from this Mac. Talk will need another download. Your saves and personal voices stay.' :
        'BouBou and its local reports will be removed. Your games, saves and personal voices stay.<label class="keep"><input type="checkbox" id="keep"> Keep downloaded models (5.1 GB)</label>',
        button('menu', 'Cancel', 'secondary') + button('removed', mac ? 'Remove files' : 'Uninstall', 'danger'),
        mac ? 'Offer cleanup before moving the app to Trash. There is no automatic cleanup on drag to Trash.' : 'Shown from Installed apps. Make the retention decision before invoking an unattended uninstaller.');
    case 'removed':
      return problem(mac ? 'Downloaded files removed' : 'BouBou removed', kept && !mac ? 'Your downloaded models were kept.' : 'Your games and saves are unchanged.', button('play', 'Done'), 'Simulated only. The preview never touches your files.');
    case 'compare':
      return [2, 'A player entry alongside the CLI', 'The left panel summarizes the existing website. The proposed route sends players straight to the download. Developers keep their terminal workflow.', comparison()];
  }
}

function show(id, announce = true) {
  const [step, title, note, html] = screen(id) || screen('play');
  currentStep = step;
  scene = id;
  document.body.dataset.os = mac ? 'mac' : 'windows';
  const route = `#${mac ? 'mac' : 'windows'}/${scene}`;
  if (location.hash !== route) history.replaceState(null, '', route);
  stage.innerHTML = html;
  $('#scene-title').textContent = title;
  $('#note').textContent = note;
  document.querySelectorAll('#platform button').forEach(button =>
    button.setAttribute('aria-pressed', button.dataset.os === document.body.dataset.os));
  document.querySelectorAll('nav button').forEach((button, i) =>
    button.setAttribute('aria-current', i === step ? 'step' : 'false'));
  const selected = $('nav [aria-current=step]');
  $('nav').scrollLeft = selected.offsetLeft - $('nav').offsetLeft - 10;
  const options = [...$('#scenario').options];
  for (const option of options) option.disabled = !option.value || !available(option.value);
  $('#scenario').value = options.some(option => option.value === scene) ? scene : '';
  if (id === 'type') $('#line').focus();
  if (id === 'answer') {
    $('#said').textContent = playerLine;
    $('#reply').textContent = /^wait here[.!]?$/i.test(playerLine) ? reply.text : 'I’m here.';
  }
  if ($('.lights, .close')) $('.lights, .close').setAttribute('aria-label', 'Close window');
  if ($('.tray')) $('.tray').setAttribute('aria-label', 'BouBou menu');
  if ($('.hold')) $('.hold').setAttribute('aria-label', 'Hold to speak');
  if ($('[data-action="voice"]')) $('[data-action="voice"]').setAttribute('aria-pressed', voice);
  if (announce) $('#announce').textContent = id === 'setup' ? $('.window h3').textContent : title;
}

function available(id) {
  if (['login', 'move'].includes(id)) return mac;
  return !mac || !['driver', 'mic', 'voice'].includes(id);
}

function go(id) {
  holding = false;
  clearTimeout(timer);
  if (!available(id)) id = 'web';
  if (id === 'type') beforeTyping = ['mic', 'return', 'answer'].includes(scene) ? scene : 'ready';
  if (id === 'menu' && ['unsupported', 'move', 'driver', 'space', 'offline', 'repair'].includes(scene)) attention = scene;
  else if (id !== 'menu') attention = null;
  if (id === 'mic') {
    micDenied = true;
    voice = false;
  }
  if (id === 'reopen') returning = true;
  if (id === 'remove') kept = false;
  if (id === 'answer' && scene !== 'type') playerLine = firstTurn.input;
  if (['setup', 'waiting', 'offline'].includes(id)) {
    if (!['setup', 'waiting', 'status', 'offline', 'menu'].includes(scene)) {
      phase = 'setup';
      progress = 42;
      paused = false;
    }
    hidden = id === 'waiting';
  } else if (id === 'menu' && scene === 'setup') hidden = true;
  else if (!['menu', 'status'].includes(id)) hidden = false;
  show(id);
  schedule();
}

function schedule() {
  clearTimeout(timer);
  if (still || paused || !(hidden || scene === 'setup')) return;
  timer = setTimeout(() => {
    if (phase === 'setup') {
      progress = Math.min(progress + 2, 100);
      if (scene === 'setup') {
        $('progress').value = progress;
        $('.numbers').innerHTML = `${amount()}<span>${progress}%</span>`;
      }
      if (progress < 100) return schedule();
      phase = 'verify';
    } else if (phase === 'check') phase = 'setup';
    else if (phase === 'verify') phase = 'test';
    else return go(hidden && scene !== 'menu' ? 'ready' : 'done');
    if (!hidden) show('setup');
    schedule();
  }, phase === 'setup' ? 350 : 1700);
}

function begin(start, offset = 0) {
  clearTimeout(timer);
  progress = offset;
  phase = start;
  paused = hidden = false;
  show('setup');
  schedule();
}

function navigate() {
  const [os, id] = location.hash.slice(1).split('/');
  reset(os === 'mac');
  go(id && available(id) && screen(id) ? id : 'play');
}

$('#scenario').onchange = event => go(event.target.value);
stage.onsubmit = event => {
  event.preventDefault();
  const line = $('#line').value.trim();
  if (!line) return;
  playerLine = line;
  go('answer');
};

document.addEventListener('click', event => {
  const control = event.target.closest('button');
  if (!control || control.closest('dialog')) return;
  const {goto: target, action: intent, os} = control.dataset;
  if (target) go(target);
  if (os) {
    reset(os === 'mac');
    go(scene);
  }
  switch (intent) {
    case 'reset': reset(mac); go('play'); break;
    case 'back': go(choices[Math.max(0, currentStep - 1)]); break;
    case 'next': go(choices[(currentStep + 1) % choices.length]); break;
    case 'open': mac ? go('move') : begin('check'); break;
    case 'check': begin('check'); break;
    case 'resume': begin('setup', progress); break;
    case 'repair': begin('verify', 100); break;
    case 'hide': go(scene === 'setup' ? 'waiting' : 'menu'); break;
    case 'pause':
      paused = !paused;
      show('setup');
      $('.window [data-action=pause]').focus();
      schedule();
      break;
    case 'login':
      autoStart = !autoStart;
      show('menu');
      $('[data-action=login]').focus();
      break;
    case 'voice':
      if (micDenied) go('voice');
      else {
        voice = !voice;
        show('menu');
        $('[data-action=voice]').focus();
      }
      break;
    case 'restore-mic':
      micDenied = false;
      voice = true;
      go('menu');
      break;
    case 'trace':
      $('pre').textContent = exchange.map(message =>
        (message.b || ['act', 'say'].includes(message.t) ? 'BouBou → app' : 'App → BouBou') +
        '\n' + JSON.stringify(message, null, 2)).join('\n\n');
      $('dialog').showModal();
      break;
  }
  if (!control.isConnected && document.activeElement === document.body) {
    stage.focus({preventScroll: true});
  }
});
stage.onchange = event => {
  if (event.target.id === 'keep') kept = event.target.checked;
  if (event.target.id === 'login') autoStart = event.target.checked;
};

let holding = false;
let heldSince;
function startHold() {
  if (!$('.hold') || !voice || holding) return;
  holding = true;
  heldSince = performance.now();
  const control = $('.hold');
  control.style.width = control.offsetWidth + 'px';
  control.textContent = 'Listening…';
  $('#announce').textContent = 'Listening';
}
function endHold(cancel = false) {
  if (!holding) return;
  holding = false;
  // The preview uses a deliberate hold as a stand-in for a spoken phrase.
  if (!$('.hold')) return;
  if (cancel || performance.now() - heldSince < 300) {
    const refocus = document.activeElement === $('.hold');
    show(scene, false);
    if (refocus) $('.hold').focus();
    $('#announce').textContent = 'Cancelled';
  } else go('answer');
}
stage.onpointerdown = event => {
  const control = event.target.closest('.hold');
  if (control) {
    control.setPointerCapture(event.pointerId);
    startHold();
  }
};
stage.onpointerup = () => endHold();
stage.onpointercancel = window.onblur = () => endHold(true);
window.onkeydown = event => {
  if ($('dialog').open || event.repeat || event.metaKey || event.altKey) return;
  if (event.key === 'Escape') {
    if (holding) return endHold(true);
    if (scene === 'type') {
      go(beforeTyping);
      $('#stage [data-goto=type]').focus();
      return;
    }
    if (scene === 'invite') go('play');
    if (scene === 'status') go('waiting');
  }
  if (event.target.matches('input, select')) return;
  if (event.target.matches('.hold') && event.code === 'Space') {
    event.preventDefault();
    startHold();
  }
  if (event.code === 'KeyT' && !event.ctrlKey) {
    const destination = $('#stage .hud[data-goto]');
    if (destination) {
      event.preventDefault();
      go(destination.dataset.goto);
    }
  }
  if (event.code === 'ControlRight') startHold();
};
window.onkeyup = event => {
  if (event.code === 'ControlRight' || event.code === 'Space') endHold();
};
stage.addEventListener('focusout', event => {
  if (holding && event.target.matches('.hold')) endHold(true);
});
window.onhashchange = navigate;
navigate();
