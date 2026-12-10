import {root} from '@lynx-js/react';
import './index.css';

// A green 40px `#box` at (0, 20) on a white 240px page, over three 80px
// buttons in a row at y 120: blue `#start`, yellow `#pause`, red `#cancel`.
//
// - A tap on `#start` calls `lynx.getElementById('box').animate(…)` from the
//   background thread, with the call shape of `@lynx-example/animation`'s
//   `animate` card: keyframes carrying a native `animation-timing-function`
//   key, and `name`, `duration`, `iterations: Infinity` and `easing` options.
//   The box slides right by 200px over 4 s, linearly, and starts again.
// - A tap on `#pause` calls the animation's `pause()`, which holds the box
//   where it is; a tap on `#start` after it calls `play()`.
// - A tap on `#cancel` calls `cancel()`, which puts the box back at x 0.
//
// The background thread logs each call as `element-animate <call> <id>`.
let animation;

function log(...words) {
  console.log(['element-animate', ...words].join(' '));
}

function start() {
  if (animation) {
    animation.play();
    log('play', animation.id);
    return;
  }
  animation = lynx.getElementById('box').animate(
    [
      {transform: 'translateX(0px)', 'animation-timing-function': 'linear'},
      {transform: 'translateX(200px)'},
    ],
    {name: 'slide', duration: 4000, iterations: Infinity, easing: 'linear'},
  );
  log('start', animation.id);
}

function pause() {
  animation?.pause();
  log('pause', animation?.id);
}

function cancel() {
  animation?.cancel();
  log('cancel', animation?.id);
  animation = undefined;
}

function App() {
  return (
    <view class='page'>
      <view id='box' class='box' />
      <view id='start' class='button start' bindtap={start} />
      <view id='pause' class='button pause' bindtap={pause} />
      <view id='cancel' class='button cancel' bindtap={cancel} />
    </view>
  );
}

root.render(<App />);
