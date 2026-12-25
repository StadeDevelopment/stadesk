(() => {
  const canvas = document.querySelector("canvas.screen");
  if (window.stadeskLab || !canvas) {
    return;
  }
  const lab = { openedMs: Date.now(), firstDrawnMs: null, frames: 0, sequence: 0, outOfOrder: 0, latency: [] };
  window.stadeskLab = lab;
  const checksum = (body) => {
    const mask = (1n << 64n) - 1n;
    let value = (body + 0x9e3779b97f4a7c15n) & mask;
    value = ((value ^ (value >> 30n)) * 0xbf58476d1ce4e5b9n) & mask;
    value = ((value ^ (value >> 27n)) * 0x94d049bb133111ebn) & mask;
    return (value ^ (value >> 31n)) & 0xffn;
  };
  const scratch = document.createElement("canvas");
  scratch.width = 16;
  scratch.height = 4;
  const reader = scratch.getContext("2d", { willReadFrequently: true });
  reader.imageSmoothingEnabled = false;
  const readStamp = () => {
    if (canvas.width < 256) {
      return null;
    }
    for (let row = 0; row < 4; row += 1) {
      for (let column = 0; column < 16; column += 1) {
        reader.drawImage(canvas, column * 16 + 8, row * 16 + 8, 1, 1, column, row, 1, 1);
      }
    }
    const pixels = reader.getImageData(0, 0, 16, 4).data;
    let value = 0n;
    for (let bit = 0; bit < 64; bit += 1) {
      if (pixels[bit * 4 + 3] === 0) {
        return null;
      }
      if (pixels[bit * 4 + 1] > 128) {
        value |= 1n << BigInt(bit);
      }
    }
    const body = value & 0x00ffffffffffffffn;
    if (value >> 56n !== checksum(body) || body === 0n) {
      return null;
    }
    return { sequence: Number(body >> 32n), capturedMs: Number(body & 0xffffffffn) };
  };
  setInterval(() => {
    const stamp = readStamp();
    if (!stamp || stamp.sequence === lab.sequence) {
      return;
    }
    lab.firstDrawnMs ??= Date.now();
    lab.outOfOrder += stamp.sequence < lab.sequence ? 1 : 0;
    lab.sequence = stamp.sequence;
    lab.frames += 1;
    lab.latency.push(((Date.now() % 4294967296) - stamp.capturedMs + 4294967296) % 4294967296);
  }, 8);
  let step = 0;
  setInterval(() => {
    step += 1;
    const box = canvas.getBoundingClientRect();
    const position = { clientX: box.left + 60 + ((step * 5) % 500), clientY: box.top + 200 + ((step * 3) % 200) };
    canvas.dispatchEvent(new MouseEvent("mousemove", { bubbles: true, ...position }));
  }, 16);
  const send = () => {
    const overlay = document.querySelector(".viewer-status");
    const latency = lab.latency.splice(0);
    const report = { ...lab, latency, overlay: overlay ? overlay.textContent : null };
    report.size = [canvas.width, canvas.height];
    report.visible = document.visibilityState === "visible";
    window.__TAURI_INTERNALS__.invoke("lab_report", { report }).catch(() => undefined);
  };
  setInterval(send, 500);
})();
