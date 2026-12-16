const $ = selector => document.querySelector(selector);
const stage = $('#stage');
const logo = '<img class="mark" src="../../assets/boubou-logo.png" alt="">';
const choices = [...document.querySelectorAll('nav button')].map(button => button.dataset.goto);
const button = (step, text, style = 'primary') => `<button class="${style}" data-goto="${step}">${text}</button>`;
const action = (name, text, style = 'quiet') => `<button class="${style}" data-action="${name}">${text}</button>`;
const icon = path => `<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${path}</svg>`;
const download = icon('<path d="M12 3v12m-5-5 5 5 5-5M4 16v4h16v-4"/>');
const tick = icon('<path d="m4 13 5 5L20 6"/>');
const file = icon('<path d="M5 3h9l5 5v13H5zM14 3v6h5M9 14h6m-6 3h4"/>');
const sampleApps = new Map([
  ['connected', 'Example App'],
  ['long-name', 'Example Studio for Collaborative Projects']
]);
let mac, scene, currentStep, timer, connection;
let progress, voice, autoStart, kept, phase, paused, attention;
const still = new URLSearchParams(location.search).has('still');

function reset(isMac) {
  mac = isMac;
  connection = null;
  voice = false;
  autoStart = !mac;
  kept = false;
  progress = 42;
  phase = null;
  paused = false;
  attention = null;
}

function site(opened = false) {
  const name = mac ? 'macOS' : 'Windows';
  const installer = mac ? 'BouBou.dmg' : 'BouBou-Setup.exe';
  return `<div class="site">
    ${logo}
    <h3>${opened ? 'Open your download' : 'Download BouBou'}</h3>
    <p>${opened ? (mac ? 'Open BouBou.dmg, then drag BouBou to Applications.' : 'Open BouBou-Setup.exe from Downloads.') :
      mac ? 'Chat offline in your apps using text.' : 'Use voice and text offline in your apps.'}</p>
    ${opened ? action('open', `${file} ${installer} <span>Open ↗</span>`, 'file') :
      button('opened', download + ` Download for ${name}`)}
    ${opened ? '' : `<div class="requirements">${mac ? 'Apple silicon · macOS 15 or later' : 'Windows 11 x64 · NVIDIA GPU with at least 8 GB of VRAM'}<br>
      English · ${size()} GB download · ${mac ? 13 : 14} GB free space</div>
      <div class="files">
        <button class="text" data-os="${mac ? 'windows' : 'mac'}">Switch to ${mac ? 'Windows' : 'macOS'}</button>
        ${button('details', 'File details', 'text')}
      </div>`}
    <div class="existing">Already installed? ${openHint()}</div>
  </div>`;
}

function size() { return mac ? 6.5 : 5.8; }
function openHint() { return `Open BouBou from ${mac ? 'Applications' : 'the Start menu'}.`; }

function windowBox(title, body, controls, detail) {
  return `<div class="window">
    <div class="bar">
      ${mac ? action('hide', '<span></span><span></span><span></span>', 'lights') : `${logo} BouBou`}
      ${mac ? '<span>BouBou</span>' : action('hide', '×', 'close')}
    </div>
    <div class="sheet">
      ${detail ? `<div class="eyebrow">${detail}</div>` : ''}
      <h3>${title}</h3>${body}
      <div class="actions">${controls}</div>
    </div>
  </div>`;
}

function desktop(content, expanded = false) {
  return `<div class="desktop">${content}
    <div class="taskbar">
      <button class="tray" aria-label="BouBou menu" aria-expanded="${expanded}"
        data-goto="${expanded ? 'background' : 'menu'}">${logo}</button>
      <span>19:42</span>
    </div>
  </div>`;
}

function preparing() {
  const title = paused ? 'Download paused' : {
    check: 'Checking your computer', setup: 'Getting ready', verify: 'Checking the files', test: 'Trying a local reply'
  }[phase];
  const transferring = phase === 'setup';
  const msg = {
    check: 'Checking hardware and free space.',
    setup: paused ? 'Progress saved. Resume anytime.' : 'You can keep using your computer.',
    verify: 'Verifying the download.',
    test: 'Sound and microphone are off.'
  }[phase];
  return windowBox(title, `<p>${msg}</p>
    <div class="progress">
      <progress aria-label="${title}" max="100" ${transferring ? `value="${progress}"` : ''}></progress>
      ${transferring ? `<div class="numbers">${amount()}<span>${progress}%</span></div>` : ''}
    </div>
    <label class="settings"><input type="checkbox" id="login" ${autoStart ? 'checked' : ''}>
      ${mac ? 'Open at Login' : 'Start with Windows'}</label>`,
    (transferring ? action('pause', paused ? 'Resume' : 'Pause', 'secondary') : '') +
    action('hide', 'Run in background', 'primary'),
    mac ? 'Apple M3 Pro · 36 GB' : 'NVIDIA GeForce RTX 4070 · 12 GB');
}

function amount() {
  return `${(progress * size() / 100).toFixed(2)} of ${size()} GB`;
}

function menu() {
  const login = mac ? 'Open at Login' : 'Start with Windows';
  const busy = phase || attention;
  const state = connection ? 'Connected' : 'Ready';
  const summary = attention ? 'Setup needs attention' : paused ? 'Download paused' : phase ? 'Setup in progress' : state;
  return `<div class="menu">
    <div class="summary"><strong>BouBou</strong>
      <small class="${busy ? '' : state.toLowerCase()}">${summary}</small>
    </div>
    ${busy ? button(attention || 'setup', 'Show setup', 'item') :
      button('done', 'Show status<span class="client" dir="auto"></span>', 'item status-row')}
    ${mac || busy ? '' : action('voice', 'Voice input' + (voice ? tick : ''), 'item')}
    <hr>
    <button data-action="login" aria-pressed="${autoStart}" class="item">${login} ${autoStart ? tick : ''}</button>
    ${busy ? '' : `${button('reports', 'Open reports folder', 'item')}
    ${button('notices', 'Licenses', 'item')}
    ${button(connection ? 'linked' : 'updates', 'Check for updates', 'item')}
    ${mac ? button(connection ? 'in-use' : 'remove', 'Remove downloaded files…', 'item') : ''}`}
    <hr>${button('reopen', 'Quit BouBou', 'item')}
  </div>`;
}

function comparison() {
  const before = mac ? '<code>npx boubou@beta</code><p>Run a command in Terminal.</p>' : '<strong>Coming soon</strong><p>No Windows installer.</p>';
  return `<div class="compare">
    <article><small>Earlier website</small><div>${logo}<h3>Get started</h3>${before}</div></article>
    <article><small>Proposed download page</small><div>${logo}<h3>Download BouBou</h3>
      ${button('web', download + ` Download for ${mac ? 'macOS' : 'Windows'}`)}
      <p>Open one file. Setup runs in the background.</p></div></article>
  </div>`;
}

// Navigation and the notes sit outside the product. Each scene also has a direct URL.
function screen(id) {
  const place = mac ? 'menu bar' : 'system tray';
  const recheck = action('check', 'Check again', 'primary');
  const panel = (title, body, control, reason) =>
    [id === attention ? 2 : 4, title, reason, desktop(windowBox(title, `<p>${body}</p>`, control))];

  switch (id) {
    case 'web':
      return [0, 'Download', 'Choose a platform or open the sample download.', site()];
    case 'details':
      return [0, 'Verify the download', 'The signed release supplies these details.',
        `<div class="site"><div class="verification"><h3>${mac ? 'BouBou.dmg' : 'BouBou-Setup.exe'}</h3>
        <p>Publisher · Shown on release<br>Version · Preview only<br>Installer size · ${mac ? 16 : 12} MB (example)</p>
        <code>SHA-256 · Available with the signed file</code>${button('web', 'Back to download', 'text')}</div></div>`];
    case 'mobile':
      return [0, 'Continue on a computer', 'The same address works on either platform.',
        `<div class="site">${logo}<h3>Get BouBou on your computer</h3>
          <p>Visit this address on a Mac or Windows PC.</p>
          <strong>runboubou.com/play</strong></div>`];
    case 'unavailable':
      return [0, 'Before qualification', 'Downloads stay off until this platform is ready.',
        `<div class="site">${logo}<h3>Download not yet available</h3>
          <p>We’re still testing BouBou for ${mac ? 'Mac' : 'Windows'}.</p></div>`];
    case 'opened':
      return [1, 'Open the installer', 'Select the file to simulate opening it from Downloads.', site(true)];
    case 'move':
      return panel('Move BouBou to Applications', 'Drag BouBou into Applications, eject the disk image, then open BouBou from Applications.', action('check', 'Open from Applications', 'primary'), 'Setup starts from Applications.');
    case 'setup':
      return [2, 'Automatic setup', 'Try pausing the download or running setup in the background.', desktop(preparing())];
    case 'background':
      return [phase || attention ? 2 : 4, 'Running in the background', `Select the toucan next to the clock in the ${place}.`, desktop('')];
    case 'done':
      if (connection) return [4, 'Connected', 'Show status reveals the full app name.',
        desktop(windowBox('Connected', '<p class="app-name" dir="auto"></p>', button('background', 'Close', 'secondary')))];
      return [3, 'Setup complete', 'Apps connect separately when they need BouBou.',
        desktop(windowBox('BouBou is ready', `<p>Use the toucan in the ${place} to manage BouBou.</p>`,
          button('background', 'Close', 'secondary')))];
    case 'reopen':
      return [4, 'BouBou is closed', openHint(),
        `<div class="site">${logo}<h3>${mac ? 'Applications' : 'Start menu'}</h3>${button(attention || (phase ? 'setup' : 'done'), 'Open BouBou')}</div>`];
    case 'unsupported':
      return panel('This computer can’t run BouBou', mac ?
        'BouBou needs an Apple silicon Mac with macOS 15 or later.' :
        'This PC has 6 GB of video memory. BouBou needs an NVIDIA card with at least 8 GB.',
        button('background', 'Close'), 'Setup stops before downloading any models.');
    case 'driver':
      return panel('Update your graphics driver', 'Install the latest supported NVIDIA driver, then check again. Your files won’t change.', recheck, 'The installer will show the required driver version.');
    case 'space':
      return panel('Free up 3.2 GB', `Make room on ${mac ? 'your startup disk' : 'drive C'} to finish. Your progress is saved.`, recheck, 'Allow room for setup and recovery.');
    case 'offline':
      return panel('Waiting for a connection', `${amount()} downloaded. BouBou resumes when you’re back online.`, action('resume', 'Retry now', 'primary'), 'Retry from the last verified download.');
    case 'repair':
      return panel(mac ? 'A file needs repair' : 'A voice file needs repair', 'Download 6.2 MB to replace this file. Other files stay intact.', action('repair', 'Repair', 'primary'), 'Only the damaged file is replaced.');
    case 'menu':
      return [4, mac ? 'Menu bar' : 'System tray',
        connection ? 'Select Show status for the full name. Choose Ready to connect to simulate a disconnect.' :
          'Select the toucan to open or dismiss this menu.', desktop(menu(), true)];
    case 'login':
      return panel('Open at Login is off', 'To start BouBou when you sign in, allow it in System Settings under Login Items.', button('menu', 'Done'), 'You can always open BouBou from Applications.');
    case 'voice':
      return panel('Voice input is off', 'You can still type. To speak, allow microphone access for desktop apps in Windows Settings.',
        button('menu', 'Not now', 'secondary') + action('restore-mic', 'Open Settings', 'primary'), 'Typing still works if access is denied.');
    case 'in-use':
      return panel('BouBou is in use', 'End the current session before removing files.', button('menu', 'Done'), 'Keep active files available until the session ends.');
    case 'linked':
      return panel('Updates can wait', 'BouBou will check again when the current session ends.', button('menu', 'Done'), 'Updates wait until BouBou is idle.');
    case 'restored':
      return panel('The previous version is ready', 'The update didn’t finish. You can still use BouBou offline.', button('menu', 'Done'), 'The last working version stays available.');
    case 'updates':
      return panel('You’re up to date', 'BouBou is ready to use offline.', button('menu', 'Done'), 'Background checks run silently.');
    case 'reports':
      return panel('Reports on this computer', 'No reports here yet. BouBou doesn’t send them automatically.', button('menu', 'Close'), 'The preview cannot access local files.');
    case 'notices':
      return panel('Licenses', 'The installed app includes the original notices for its software, models and voices.', button('menu', 'Close'), 'All licenses are available offline.');
    case 'remove':
      return panel(mac ? 'Remove downloaded files?' : 'Uninstall BouBou?',
        mac ? 'Free up 7.8 GB on this Mac. You’ll need to download these files again. Personal files and voices stay.' :
        'Remove BouBou, its settings and reports from this PC. Personal files and voices stay.<label class="keep"><input type="checkbox" id="keep"> Keep downloaded models (5.1 GB)</label>',
        button('menu', 'Cancel', 'secondary') + button('removed', mac ? 'Remove files' : 'Uninstall', 'danger'),
        mac ? 'Remove downloads before moving the app to Trash.' : 'Start in Settings → Apps → Installed apps.');
    case 'removed': {
      const title = mac ? 'Downloaded files removed' : 'BouBou removed';
      const message = mac ? 'Move BouBou to the Trash to remove the app.' :
        kept ? 'Your downloaded models were kept.' : 'Your personal files are unchanged.';
      return [4, title, 'This preview leaves all files untouched.',
        `<div class="site">${logo}<h3>${title}</h3><p>${message}</p>${button('web', 'Done')}</div>`];
    }
    case 'compare':
      return [0, 'From the website to setup', 'The installer replaces npm in stages. The CLI stays available.', comparison()];
  }
}

function show(id) {
  const view = screen(id);
  if (!view) return go('web');
  const [step, title, note, html] = view;
  currentStep = step;
  scene = id;
  document.body.dataset.os = mac ? 'mac' : 'windows';
  const selection = id === 'menu' && connection ? connection : id;
  const route = `#${mac ? 'mac' : 'windows'}/${selection}`;
  if (location.hash !== route) history.replaceState(null, '', route);
  stage.innerHTML = html;
  const name = $('.client, .app-name');
  if (name) name.textContent = sampleApps.get(connection) || '';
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
  const setupMenu = id === 'menu' && (phase || attention);
  $('#scenario').value = !setupMenu && options.some(option => option.value === selection) ? selection : '';
  if ($('.lights, .close')) $('.lights, .close').setAttribute('aria-label', 'Close window');
  if ($('[data-action="voice"]')) $('[data-action="voice"]').setAttribute('aria-pressed', voice);
  const status = id === 'menu' ? $('.summary small').textContent : id === 'setup' ? $('.window h3').textContent : title;
  $('#announce').textContent = name?.textContent ? `${status}, ${name.textContent}` : status;
}

function available(id) {
  if (['login', 'move'].includes(id)) return mac;
  return !mac || !['driver', 'voice'].includes(id);
}

function go(id) {
  if (!available(id)) id = 'web';
  if (['offline', 'space'].includes(id) && !phase && !attention) progress = 42;
  if (!['menu', 'background', 'reopen'].includes(id)) {
    attention = ['unsupported', 'move', 'driver', 'space', 'offline', 'repair'].includes(id) ? id : null;
    if (id === 'setup' && !phase) return begin('setup', 42);
    if (id !== 'setup') {
      phase = null;
      paused = false;
    }
  }
  if (id === 'reopen' || id === 'web') connection = null;
  if (id === 'remove') kept = false;
  if (id === 'login') autoStart = false;
  if (id === 'voice') voice = false;
  show(id);
  schedule();
}

function schedule() {
  clearTimeout(timer);
  if (still || paused || !phase || scene === 'reopen') return;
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
    else {
      phase = null;
      if (scene === 'menu') {
        const focused = stage.contains(document.activeElement);
        show('menu');
        if (focused) $('.menu .item').focus({preventScroll: true});
      } else if (scene === 'setup') go('done');
      return;
    }
    if (scene === 'setup') show('setup');
    schedule();
  }, phase === 'setup' ? 350 : 1700);
}

function begin(start, offset = 0) {
  progress = offset;
  phase = start;
  paused = false;
  attention = null;
  show('setup');
  schedule();
}

// A review scenario can jump straight to a healthy installation.
function choose(id) {
  connection = sampleApps.has(id) ? id : null;
  if (connection || id === 'menu') {
    phase = attention = null;
    paused = false;
    id = 'menu';
  }
  go(id);
}

function navigate() {
  const [os, id] = location.hash.slice(1).split('/');
  reset(os === 'mac');
  choose(id || 'web');
}

$('#scenario').onchange = event => choose(event.target.value);
document.addEventListener('click', event => {
  const control = event.target.closest('button');
  if (!control) return;
  const {goto: target, action: intent, os} = control.dataset;
  if (target) {
    if (control.closest('nav') && target !== 'menu') connection = null;
    go(target);
    if (control.classList.contains('tray')) $('.menu .item, .tray').focus({preventScroll: true});
  }
  if (os && os !== document.body.dataset.os) {
    const selected = connection || scene;
    reset(os === 'mac');
    choose(selected);
  }
  switch (intent) {
    case 'reset': reset(mac); go('web'); break;
    case 'back': choose(choices[Math.max(0, currentStep - 1)]); break;
    case 'next': go(choices[(currentStep + 1) % choices.length]); break;
    case 'open': mac ? go('move') : begin('check'); break;
    case 'check': begin('check', scene === 'space' ? progress : 0); break;
    case 'resume': begin('setup', progress); break;
    case 'repair': begin('verify', 100); break;
    case 'hide': go('background'); break;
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
      voice = !voice;
      show('menu');
      $('[data-action=voice]').focus();
      break;
    case 'restore-mic':
      voice = true;
      go('menu');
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

document.addEventListener('keydown', event => {
  if (event.key === 'Escape' && scene === 'menu' && stage.contains(event.target)) {
    go('background');
    $('.tray').focus();
  }
});
window.onhashchange = navigate;
navigate();
