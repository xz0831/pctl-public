// The sealed diagram renderer of the web reader: one hidden frame per reader, holding no document.
// The reader posts each Mermaid block as `{id, b, text, c}` (`id` its showing of a note, `c` its
// colours as `bg,fg,line,surface`); pele (a pinned asset, loaded once) renders it in a blob Worker
// that is ended after 3 s, and the answer goes back as `{id, b, svg}` or `{id, b, error}`, one
// block at a time. The reader shows the SVG as an image.
(() => {
  'use strict';
  const data = JSON.parse(document.getElementById('src').textContent);
  const queue = [];
  let worker = null, busy = false;
  // The colours go inside the picture: a page's CSS does not reach an image. Six hex digits each,
  // or pele's own (dark where the system is).
  const css = c => {
    const v = typeof c === 'string' ? c.split(',') : [];
    if (v.length !== 4 || !v.every(x => /^[0-9a-f]{6}$/i.test(x))) {
      return 'svg:root{--pele-font:system-ui,sans-serif}@media(prefers-color-scheme:dark){svg:root{--pele-bg:#1e1e1e;--pele-fg:#e6e6e6;' +
        '--pele-line:#e6e6e6;--pele-muted:#a0a0a0;--pele-border:#555;--pele-surface:#2a2a2a;--pele-surface-alt:#333}}';
    }
    return `svg:root{--pele-font:system-ui,sans-serif;--pele-bg:#${v[0]};--pele-fg:#${v[1]};--pele-line:#${v[1]};--pele-muted:#${v[2]};` +
      `--pele-border:#${v[2]};--pele-surface:#${v[3]};--pele-surface-alt:#${v[3]}}`;
  };
  const styled = (svg, c) => svg.replace(/<svg\b[^>]*>/, open => open + '<style>' + css(c) + '</style>');
  // The Worker says when pele is loaded: the time a render may take starts there, not while pele
  // comes over the wire (the reader's own 5 s covers that, and a late picture still shows).
  let ready = false, running = null, stopRunning = null, rendering = false;
  const start = () => {
    const code = `importScripts(${JSON.stringify(data.pele)});
      self.postMessage({ ready: true });
      self.onmessage = event => {
        try { self.postMessage({ svg: pele.render(event.data, { links: false, images: false }).svg }); }
        catch (error) { self.postMessage({ error: String((error && error.message) || error) }); }
      };`;
    worker = new Worker(URL.createObjectURL(new Blob([code], { type: 'text/javascript' })));
    ready = false;
  };
  const next = () => {
    if (busy || !queue.length) return;
    busy = true;
    const job = queue.shift();
    let timer;
    const done = reply => {
      clearTimeout(timer);
      busy = false;
      running = stopRunning = null;
      rendering = false;
      parent.postMessage(Object.assign({ id: job.id, b: job.b }, reply), '*');
      next();
    };
    // A render that does not end is ended with its Worker; the next block gets a new one.
    const stop = error => { if (worker) worker.terminate(); worker = null; done({ error }); };
    running = job;
    stopRunning = stop;
    const render = () => {
      if (job.dropped) { done({ error: 'another note is shown' }); return; }
      rendering = true;
      timer = setTimeout(() => stop('it took longer than 3 s'), 3000);
      worker.onmessage = event => {
        const svg = event.data && event.data.svg;
        done(typeof svg === 'string' ? { svg: styled(svg, job.c) } : { error: String((event.data && event.data.error) || 'no picture') });
      };
      worker.postMessage(job.text);
    };
    try {
      if (!worker) start();
      worker.onerror = () => stop('the renderer did not start');
      if (ready) {
        render();
      } else {
        worker.onmessage = event => { if (event.data && event.data.ready) { ready = true; render(); } };
      }
    } catch (error) {
      stop(String(error));
    }
  };
  addEventListener('message', event => {
    const m = event.data;
    if (event.source !== parent || !m || typeof m.id !== 'string' || !Number.isInteger(m.b) || typeof m.text !== 'string') return;
    // Another note is shown: what was left of the last one is dropped, so it does not keep this one waiting.
    for (let i = queue.length - 1; i >= 0; i--) if (queue[i].id !== m.id) queue.splice(i, 1);
    // A render of it is ended; one still waiting for pele lets pele finish loading.
    if (running && running.id !== m.id) {
      if (rendering) stopRunning('another note is shown');
      else running.dropped = true;
    }
    queue.push({ id: m.id, b: m.b, text: m.text, c: m.c });
    next();
  });
})();
