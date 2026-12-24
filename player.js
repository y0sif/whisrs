const copy = document.querySelector('#copy');
copy.hidden = false;
let reset;
copy.addEventListener('click', async () => {
  const code = copy.previousElementSibling;
  try {
    await navigator.clipboard.writeText(code.textContent);
    copy.textContent = 'Copied';
  } catch {
    window.getSelection().selectAllChildren(code);
    copy.textContent = 'Ctrl+C';
  }
  document.querySelector('#status').textContent = copy.textContent;
  clearTimeout(reset);
  reset = setTimeout(() => {copy.textContent = 'Copy';}, 1800);
});

function setUpPlayer() {
  const player = document.querySelector('.player');
  const video = player.querySelector('video');
  const controls = player.querySelector('.controls');
  const play = player.querySelector('#play');
  const full = player.querySelector('#full');
  const seek = player.querySelector('input');
  const time = player.querySelector('.time');
  const reduced = matchMedia('(prefers-reduced-motion: reduce)');
  let auto = !reduced.matches && !navigator.connection?.saveData;
  const label = (control, text) => {
    control.title = text;
    control.setAttribute('aria-label', text);
  };
  const stamp = seconds => '0:' + String(Math.floor(seconds)).padStart(2,'0');
  function progress() {
    if (!Number.isFinite(video.duration)) return;
    if (Number(seek.max) !== video.duration) seek.max = video.duration;
    seek.style.setProperty('--pct', (video.currentTime / video.duration * 100) + '%');
    seek.value = video.currentTime;
    const value = stamp(video.currentTime) + ' / ' + stamp(Math.round(video.duration));
    if (value !== time.textContent) time.textContent = value;
    if (seek.getAttribute('aria-valuetext') !== value) seek.setAttribute('aria-valuetext', value);
  }
  const start = () => video.play().catch(() => label(play, 'Play'));
  function toggle() {
    auto = false;
    if (video.paused) start();
    else video.pause();
  }
  play.onclick = video.onclick = toggle;
  player.querySelector('#replay').onclick = () => {
    auto = false;
    video.currentTime = 0;
    start();
  };
  let paint;
  function tick() {
    progress();
    if (!video.paused) paint = requestAnimationFrame(tick);
  }
  video.onplay = () => {
    label(play, 'Pause');
    cancelAnimationFrame(paint);
    tick();
  };
  video.onpause = () => {
    cancelAnimationFrame(paint);
    label(play, 'Play');
    progress();
  };
  video.onended = () => {auto = false;};
  video.onloadedmetadata = video.ontimeupdate = progress;
  seek.oninput = () => {
    auto = false;
    video.currentTime = Number(seek.value);
    progress();
  };
  if (document.fullscreenEnabled && player.requestFullscreen) {
    full.hidden = false;
    full.onclick = () => document.fullscreenElement ? document.exitFullscreen() : player.requestFullscreen();
    document.addEventListener('fullscreenchange', () => label(full, document.fullscreenElement ? 'Exit full screen' : 'Full screen'));
  } else if (video.webkitEnterFullscreen) {
    full.hidden = false;
    full.onclick = () => video.webkitEnterFullscreen();
  }
  controls.hidden = false;
  video.controls = false;
  progress();
  if ('IntersectionObserver' in window) {
    new IntersectionObserver(([entry]) => {
      if (entry.intersectionRatio < .15) video.pause();
      else if (auto && entry.intersectionRatio >= .65) start();
    }, {threshold:[.15,.65]}).observe(video);
  }
  reduced.addEventListener('change', () => {
    if (reduced.matches) {auto = false; video.pause();}
  });
}
setUpPlayer();

function reveal(){
  const target=document.getElementById(location.hash.slice(1));
  if(target?.matches('details')) target.open=true;
}
reveal();
window.addEventListener('hashchange',reveal);
