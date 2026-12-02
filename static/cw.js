// Morse decoder fed from the browser's audio stream (CW mode puts the carrier
// at a ~700 Hz tone; we search 400-1000 Hz in case the VFO is a little off).
//
//   PCM -> 5 ms blocks -> Goertzel bank -> pick the steadiest tone
//       -> envelope vs adaptive threshold -> mark/space durations
//       -> dit/dah + gap classes from an adaptive dit length -> text
"use strict";

const CwDecoder = (() => {
  const TABLE = {
    ".-": "A", "-...": "B", "-.-.": "C", "-..": "D", ".": "E", "..-.": "F", "--.": "G", "....": "H",
    "..": "I", ".---": "J", "-.-": "K", ".-..": "L", "--": "M", "-.": "N", "---": "O", ".--.": "P",
    "--.-": "Q", ".-.": "R", "...": "S", "-": "T", "..-": "U", "...-": "V", ".--": "W", "-..-": "X",
    "-.--": "Y", "--..": "Z",
    "-----": "0", ".----": "1", "..---": "2", "...--": "3", "....-": "4", ".....": "5", "-....": "6",
    "--...": "7", "---..": "8", "----.": "9",
    ".-.-.-": ".", "--..--": ",", "..--..": "?", "-..-.": "/", "-...-": "=", ".-.-.": "+",
    "-....-": "-", ".--.-.": "@", "---...": ":", "-.--.": "(", "-.--.-": ")", ".----.": "'",
    ".-..-.": '"', "-.-.--": "!", "..--.-": "_", "...-..-": "$",
    // Prosigns
    "...-.-": "<SK>", ".-...": "<AS>", "-.-.-": "<KA>", "...-.": "<SN>", "........": "<HH>",
  };

  const FREQS = [];
  for (let f = 400; f <= 1000; f += 25) FREQS.push(f);

  function create(onText) {
    const d = {
      rate: 0, blockLen: 0, coeffs: null, buf: null, fill: 0, blockMs: 5,
      binAvg: new Float32Array(FREQS.length), pitchIdx: FREQS.indexOf(700),
      env: null,                   // smoothed envelope, dB
      hist: new Float32Array(600), histN: 0, histAt: 0,  // last 3 s of envelope
      lo: 0, hi: 0,                // key-up / key-down cluster means, dB
      key: false, runMs: 0,        // current mark/space and how long it has lasted
      pendingMark: null,           // ended mark not yet trusted (could be a dropout)
      spaceBefore: 0,              // length of the space a new mark interrupted
      dit: 60, dah: 180,           // ms, starts at 20 WPM
      gaps: [], wordGap: 5,        // recent inter-letter/word gaps (dits); word threshold
      sym: "",                     // dits/dahs of the letter in progress
      wordDone: true,
      snrDb: 0,
      warm: 0,                     // block counter (split() cadence)
    };

    function setRate(rate) {
      d.rate = rate;
      d.blockLen = Math.round(rate * d.blockMs / 1000);
      d.buf = new Float32Array(d.blockLen);
      d.coeffs = FREQS.map((f) => 2 * Math.cos((2 * Math.PI * f) / rate));
      d.fill = 0;
    }

    function emit(s) { if (s) onText(s); }

    function endLetter() {
      if (!d.sym) return;
      emit(TABLE[d.sym] || "*");
      d.sym = "";
      d.wordDone = false;
    }

    // Two-cluster tracking: classify against the geometric midpoint of the
    // dit and dah estimates, then pull both (the other one via the 1:3
    // ratio) so a fast or slow sender converges within a few letters.
    function onMarkEnd(ms) {
      if (ms < Math.sqrt(d.dit * d.dah)) {
        d.sym += ".";
        d.dit += 0.2 * (ms - d.dit);
        d.dah += 0.1 * (3 * ms - d.dah);
      } else {
        d.sym += "-";
        d.dah += 0.2 * (ms - d.dah);
        d.dit += 0.1 * (ms / 3 - d.dit);
      }
      d.dit = Math.max(20, Math.min(240, d.dit)); // 60..5 WPM
      d.dah = Math.max(2 * d.dit, Math.min(5 * d.dit, d.dah));
      if (d.sym.length > 8) d.sym = d.sym.slice(-8);
    }

    // Otsu: split the recent envelope into key-up and key-down levels.
    // Robust to fading and noise spikes, unlike tracking min/max.
    function split() {
      const v = d.hist.slice(0, d.histN).sort();
      const n = v.length;
      let tot = 0;
      for (let i = 0; i < n; i++) tot += v[i];
      let sum = 0, best = -1;
      for (let i = 1; i < n; i++) {
        sum += v[i - 1];
        const m0 = sum / i, m1 = (tot - sum) / (n - i), w = i / n;
        const bv = w * (1 - w) * (m1 - m0) * (m1 - m0);
        if (bv > best) { best = bv; d.lo = m0; d.hi = m1; }
      }
      d.snrDb = d.hi - d.lo;
    }

    // Gaps between letters vs words: Otsu over the last 40 gaps, so it
    // copes with Farnsworth spacing (20 WPM characters, 5-dit letter gaps)
    // that a fixed 5-dit word threshold splits into "P O TA".
    function wordThreshold() { return d.wordGap; }
    function learnGap(g) {
      if (g < 2 || g > 14) return;          // inside a letter / a pause, not spacing
      d.gaps.push(Math.log(g));             // log: 3 vs 7 and 5 vs 9 split alike
      if (d.gaps.length > 40) d.gaps.shift();
      if (d.gaps.length < 8) return;
      const v = d.gaps.slice().sort((x, y) => x - y), n = v.length;
      let tot = 0;
      for (const x of v) tot += x;
      let sum = 0, best = -1, m0 = 0, m1 = 0;
      for (let i = 1; i < n; i++) {
        sum += v[i - 1];
        const a = sum / i, b = (tot - sum) / (n - i), w = i / n;
        const bv = w * (1 - w) * (b - a) * (b - a);
        if (bv > best) { best = bv; m0 = a; m1 = b; }
      }
      // Two real clusters -> split between them; otherwise it's all letter
      // gaps (one long word), so sit well above them.
      const t = m1 - m0 > Math.log(1.4) ? Math.exp((m0 + m1) / 2) : 1.6 * Math.exp(tot / n);
      d.wordGap = Math.max(4, Math.min(12, t));
    }

    function block() {
      // Goertzel power per candidate pitch.
      const n = d.blockLen, x = d.buf, pw = new Float32Array(FREQS.length);
      for (let k = 0; k < FREQS.length; k++) {
        const c = d.coeffs[k];
        let s1 = 0, s2 = 0;
        for (let i = 0; i < n; i++) { const s0 = x[i] + c * s1 - s2; s2 = s1; s1 = s0; }
        pw[k] = (s1 * s1 + s2 * s2 - c * s1 * s2) / (n * n);
      }
      // Slowly track which bin carries the keyed tone (~1 s memory), with
      // hysteresis so the pitch doesn't flap between neighbours.
      let best = 0;
      for (let k = 0; k < FREQS.length; k++) {
        d.binAvg[k] += 0.005 * (pw[k] - d.binAvg[k]);
        if (d.binAvg[k] > d.binAvg[best]) best = k;
      }
      if (d.binAvg[best] > 1.5 * d.binAvg[d.pitchIdx]) d.pitchIdx = best;
      const k = d.pitchIdx;
      const e = Math.max(pw[k], k > 0 ? pw[k - 1] : 0, k < FREQS.length - 1 ? pw[k + 1] : 0) + 1e-12;

      // Smooth over ~2 blocks in dB: single 5 ms Goertzel outputs on noise
      // swing wildly, and a linear average takes ~80 ms to fall out of a
      // strong tone (longer than a dit gap).
      const raw = 10 * Math.log10(e);
      d.env = d.env === null ? raw : d.env + 0.5 * (raw - d.env);
      const le = d.env;
      d.hist[d.histAt] = le;
      d.histAt = (d.histAt + 1) % d.hist.length;
      if (d.histN < d.hist.length) d.histN++;
      if (++d.warm % 10 === 0 && d.histN >= 100) split();

      // Key between the two clusters, with hysteresis. Gate on their
      // separation: band noise alone splits 4-5 dB apart, a readable
      // signal 10-15 dB (measured on 20m), so 8 dB.
      const sep = d.hi - d.lo, mid = (d.lo + d.hi) / 2;
      const on = d.histN >= 100 && sep > 8 && le > mid + (d.key ? -0.15 : 0.15) * sep;

      // Debounce: a blip shorter than 30% of a dit is folded into whatever
      // surrounds it, so QSB dropouts don't split a dah and noise pops
      // don't reset the gap timer between letters.
      const glitch = d.dit * 0.3;
      if (on && !d.key) {
        if (d.pendingMark !== null && d.runMs < glitch) {
          d.runMs += d.pendingMark;      // dropout inside a mark: rejoin it
          d.pendingMark = null;
        } else {
          commitMark();
          learnGap(d.runMs / d.dit);
          d.spaceBefore = d.runMs;
          d.runMs = 0;
        }
        d.key = true;
      } else if (!on && d.key) {
        if (d.runMs < glitch) d.runMs += d.spaceBefore;  // noise pop: still a space
        else { d.pendingMark = d.runMs; d.runMs = 0; }
        d.key = false;
      }
      advance();
    }

    function commitMark() {
      if (d.pendingMark === null) return;
      onMarkEnd(d.pendingMark);
      d.pendingMark = null;
    }

    function advance() {
      d.runMs += d.blockMs;
      if (!d.key && d.runMs >= d.dit * 0.3) commitMark();
      if (!d.key) {
        if (d.sym && d.runMs > d.dit * 2) endLetter();
        if (!d.wordDone && d.runMs > d.dit * wordThreshold()) { emit(" "); d.wordDone = true; }
      }
    }

    return {
      // `open` false = the server squelch muted this chunk (all zeros).
      // That's key-up time, but must not drag the noise estimate to zero,
      // or every squelch opening would read as a mark.
      push(pcm, rate, open = true) {
        if (rate !== d.rate) setRate(rate);
        if (!open) {
          if (d.key) { d.pendingMark = d.runMs; d.key = false; d.runMs = 0; }
          d.fill = 0;
          for (let n = Math.round(pcm.length / d.blockLen); n > 0; n--) advance();
          return;
        }
        for (let i = 0; i < pcm.length; i++) {
          d.buf[d.fill++] = pcm[i] / 32768;
          if (d.fill === d.blockLen) { d.fill = 0; block(); }
        }
      },
      reset() {
        d.gaps = []; d.wordGap = 5; d.sym = ""; d.key = false; d.runMs = 0; d.wordDone = true; d.pendingMark = null; d.spaceBefore = 0;
        d.binAvg.fill(0); d.pitchIdx = FREQS.indexOf(700); d.env = null; d.histN = d.histAt = 0; d.lo = d.hi = 0; d.snrDb = 0; d.warm = 0;
      },
      get wpm() { return Math.round(1200 / d.dit); },
      get pitch() { return FREQS[d.pitchIdx]; },
      get snrDb() { return d.snrDb; },
      get keyed() { return d.key; },
    };
  }

  return { create };
})();
