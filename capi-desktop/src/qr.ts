// Lightweight ISO/IEC 18004 QR Code generator (Byte mode, EC Level L, Versions 1..10)

const GF_EXP = new Uint8Array(512);
const GF_LOG = new Uint8Array(256);

(() => {
  let x = 1;
  for (let i = 0; i < 255; i++) {
    GF_EXP[i] = x;
    GF_LOG[x] = i;
    x <<= 1;
    if (x & 0x100) x ^= 0x11d;
  }
  for (let i = 255; i < 512; i++) {
    GF_EXP[i] = GF_EXP[i - 255];
  }
})();

function gfMul(a: number, b: number): number {
  if (a === 0 || b === 0) return 0;
  return GF_EXP[GF_LOG[a] + GF_LOG[b]];
}

function rsGeneratorPoly(degree: number): Uint8Array {
  let poly = new Uint8Array([1]);
  for (let i = 0; i < degree; i++) {
    const next = new Uint8Array(poly.length + 1);
    const factor = GF_EXP[i];
    for (let j = 0; j < poly.length; j++) {
      next[j] ^= poly[j];
      next[j + 1] ^= gfMul(poly[j], factor);
    }
    poly = next;
  }
  return poly;
}

function rsRemainder(data: Uint8Array, ecLen: number): Uint8Array {
  const gen = rsGeneratorPoly(ecLen);
  const res = new Uint8Array(ecLen);
  for (let i = 0; i < data.length; i++) {
    const factor = data[i] ^ res[0];
    res.copyWithin(0, 1);
    res[ecLen - 1] = 0;
    for (let j = 0; j < ecLen; j++) {
      res[j] ^= gfMul(gen[j + 1], factor);
    }
  }
  return res;
}

interface VersionSpec {
  version: number;
  totalCodewords: number;
  ecPerBlock: number;
  blocks: number;
  dataCapacityBytes: number; // Max raw byte-mode payload length
}

// EC Level L specifications for Versions 1..10 (1-block / 2-block / 4-block regular layouts)
const VERSION_SPECS: VersionSpec[] = [
  { version: 1, totalCodewords: 26, ecPerBlock: 7, blocks: 1, dataCapacityBytes: 17 },
  { version: 2, totalCodewords: 44, ecPerBlock: 10, blocks: 1, dataCapacityBytes: 32 },
  { version: 3, totalCodewords: 70, ecPerBlock: 15, blocks: 1, dataCapacityBytes: 53 },
  { version: 4, totalCodewords: 100, ecPerBlock: 20, blocks: 1, dataCapacityBytes: 78 },
  { version: 5, totalCodewords: 134, ecPerBlock: 26, blocks: 1, dataCapacityBytes: 106 },
  { version: 6, totalCodewords: 172, ecPerBlock: 18, blocks: 2, dataCapacityBytes: 134 },
  { version: 7, totalCodewords: 196, ecPerBlock: 20, blocks: 2, dataCapacityBytes: 154 },
  { version: 8, totalCodewords: 242, ecPerBlock: 24, blocks: 2, dataCapacityBytes: 192 },
  { version: 9, totalCodewords: 292, ecPerBlock: 30, blocks: 2, dataCapacityBytes: 230 },
  { version: 10, totalCodewords: 346, ecPerBlock: 18, blocks: 4, dataCapacityBytes: 271 },
];

const ALIGNMENT_CENTERS: Record<number, number[]> = {
  1: [],
  2: [6, 18],
  3: [6, 22],
  4: [6, 26],
  5: [6, 30],
  6: [6, 34],
  7: [6, 22, 38],
  8: [6, 24, 42],
  9: [6, 26, 46],
  10: [6, 28, 50],
};

function getVersionInfoBits(version: number): number {
  let rem = version << 12;
  for (let i = 17; i >= 12; i--) {
    if ((rem >>> i) & 1) rem ^= 0x1f25 << (i - 12);
  }
  return (version << 12) | rem;
}

function getFormatInfoBits(mask: number): number {
  // EC Level L = 01
  const data = (0b01 << 3) | mask;
  let rem = data << 10;
  for (let i = 14; i >= 10; i--) {
    if ((rem >>> i) & 1) rem ^= 0x537 << (i - 10);
  }
  return ((data << 10) | rem) ^ 0x5412;
}

export function generateQrMatrix(text: string): boolean[][] | null {
  const bytes = new TextEncoder().encode(text);
  const spec = VERSION_SPECS.find(v => bytes.length <= v.dataCapacityBytes);
  if (!spec) return null;

  const totalDataCodewords = spec.totalCodewords - spec.ecPerBlock * spec.blocks;
  const bitBuf: number[] = [];
  const pushBits = (val: number, len: number) => {
    for (let i = len - 1; i >= 0; i--) bitBuf.push((val >>> i) & 1);
  };

  // Mode indicator: Byte = 0100
  pushBits(0b0100, 4);
  // Character count indicator (8 bits for versions 1..9, 16 bits for 10+)
  pushBits(bytes.length, spec.version >= 10 ? 16 : 8);
  for (const b of bytes) pushBits(b, 8);

  const totalDataBits = totalDataCodewords * 8;
  const termLen = Math.min(4, totalDataBits - bitBuf.length);
  pushBits(0, termLen);
  while (bitBuf.length % 8 !== 0) bitBuf.push(0);

  const dataBytes = new Uint8Array(totalDataCodewords);
  for (let i = 0; i < bitBuf.length / 8; i++) {
    let byte = 0;
    for (let b = 0; b < 8; b++) byte = (byte << 1) | bitBuf[i * 8 + b];
    dataBytes[i] = byte;
  }
  const padBytes = [0xec, 0x11];
  let padIdx = 0;
  for (let i = bitBuf.length / 8; i < totalDataCodewords; i++) {
    dataBytes[i] = padBytes[padIdx % 2];
    padIdx++;
  }

  // Split into blocks and compute EC codewords
  const shortBlockLen = Math.floor(totalDataCodewords / spec.blocks);
  const longBlocks = totalDataCodewords % spec.blocks;
  const dataBlocks: Uint8Array[] = [];
  const ecBlocks: Uint8Array[] = [];
  let offset = 0;
  for (let b = 0; b < spec.blocks; b++) {
    const len = shortBlockLen + (b >= spec.blocks - longBlocks ? 1 : 0);
    const blk = dataBytes.slice(offset, offset + len);
    offset += len;
    dataBlocks.push(blk);
    ecBlocks.push(rsRemainder(blk, spec.ecPerBlock));
  }

  const finalCodewords: number[] = [];
  const maxDataLen = shortBlockLen + (longBlocks > 0 ? 1 : 0);
  for (let i = 0; i < maxDataLen; i++) {
    for (let b = 0; b < spec.blocks; b++) {
      if (i < dataBlocks[b].length) finalCodewords.push(dataBlocks[b][i]);
    }
  }
  for (let i = 0; i < spec.ecPerBlock; i++) {
    for (let b = 0; b < spec.blocks; b++) {
      finalCodewords.push(ecBlocks[b][i]);
    }
  }

  const size = spec.version * 4 + 17;
  const modules: number[][] = Array.from({ length: size }, () => Array(size).fill(-1));
  const isFunc: boolean[][] = Array.from({ length: size }, () => Array(size).fill(false));

  const setFunc = (r: number, c: number, val: boolean) => {
    if (r >= 0 && r < size && c >= 0 && c < size) {
      modules[r][c] = val ? 1 : 0;
      isFunc[r][c] = true;
    }
  };

  const drawFinder = (r0: number, c0: number) => {
    for (let dr = -1; dr <= 7; dr++) {
      for (let dc = -1; dc <= 7; dc++) {
        const r = r0 + dr;
        const c = c0 + dc;
        if (r < 0 || r >= size || c < 0 || c >= size) continue;
        const inOuter = dr >= 0 && dr <= 6 && dc >= 0 && dc <= 6;
        const onBorder = dr === 0 || dr === 6 || dc === 0 || dc === 6;
        const inCenter = dr >= 2 && dr <= 4 && dc >= 2 && dc <= 4;
        setFunc(r, c, inOuter && (onBorder || inCenter));
      }
    }
  };

  drawFinder(0, 0);
  drawFinder(0, size - 7);
  drawFinder(size - 7, 0);

  // Timing patterns
  for (let i = 8; i < size - 8; i++) {
    setFunc(6, i, i % 2 === 0);
    setFunc(i, 6, i % 2 === 0);
  }

  // Dark module
  setFunc(size - 8, 8, true);

  // Alignment patterns
  const centers = ALIGNMENT_CENTERS[spec.version] || [];
  for (const rCenter of centers) {
    for (const cCenter of centers) {
      if (isFunc[rCenter][cCenter]) continue;
      for (let dr = -2; dr <= 2; dr++) {
        for (let dc = -2; dc <= 2; dc++) {
          const val = Math.max(Math.abs(dr), Math.abs(dc)) !== 1;
          setFunc(rCenter + dr, cCenter + dc, val);
        }
      }
    }
  }

  // Reserve format info areas
  for (let i = 0; i <= 8; i++) {
    if (!isFunc[8][i]) setFunc(8, i, false);
    if (!isFunc[i][8]) setFunc(i, 8, false);
  }
  for (let i = size - 8; i < size; i++) {
    if (!isFunc[8][i]) setFunc(8, i, false);
    if (!isFunc[i][8]) setFunc(i, 8, false);
  }

  // Version info (versions >= 7)
  if (spec.version >= 7) {
    const vBits = getVersionInfoBits(spec.version);
    for (let i = 0; i < 18; i++) {
      const bit = ((vBits >>> i) & 1) === 1;
      const a = size - 11 + (i % 3);
      const b = Math.floor(i / 3);
      setFunc(a, b, bit);
      setFunc(b, a, bit);
    }
  }

  // Place data bits in zigzag
  const allBits: number[] = [];
  for (const cw of finalCodewords) {
    for (let b = 7; b >= 0; b--) allBits.push((cw >>> b) & 1);
  }

  let bitIdx = 0;
  let upward = true;
  for (let right = size - 1; right >= 1; right -= 2) {
    if (right === 6) right = 5;
    for (let i = 0; i < size; i++) {
      const r = upward ? size - 1 - i : i;
      for (let colOff = 0; colOff < 2; colOff++) {
        const c = right - colOff;
        if (!isFunc[r][c]) {
          modules[r][c] = bitIdx < allBits.length ? allBits[bitIdx++] : 0;
        }
      }
    }
    upward = !upward;
  }

  // Evaluate masks 0..7 and pick lowest penalty
  const applyMaskAndFormat = (mask: number): boolean[][] => {
    const grid: boolean[][] = Array.from({ length: size }, (_, r) =>
      Array.from({ length: size }, (__, c) => {
        const raw = modules[r][c] === 1;
        if (isFunc[r][c]) return raw;
        let invert = false;
        switch (mask) {
          case 0: invert = (r + c) % 2 === 0; break;
          case 1: invert = r % 2 === 0; break;
          case 2: invert = c % 3 === 0; break;
          case 3: invert = (r + c) % 3 === 0; break;
          case 4: invert = (Math.floor(r / 2) + Math.floor(c / 3)) % 2 === 0; break;
          case 5: invert = ((r * c) % 2) + ((r * c) % 3) === 0; break;
          case 6: invert = (((r * c) % 2) + ((r * c) % 3)) % 2 === 0; break;
          case 7: invert = (((r + c) % 2) + ((r * c) % 3)) % 2 === 0; break;
        }
        return invert ? !raw : raw;
      })
    );

    const fmt = getFormatInfoBits(mask);
    for (let i = 0; i <= 5; i++) grid[8][i] = ((fmt >>> i) & 1) === 1;
    grid[8][7] = ((fmt >>> 6) & 1) === 1;
    grid[8][8] = ((fmt >>> 7) & 1) === 1;
    grid[7][8] = ((fmt >>> 8) & 1) === 1;
    for (let i = 9; i < 15; i++) grid[14 - i][8] = ((fmt >>> i) & 1) === 1;

    for (let i = 0; i < 8; i++) grid[8][size - 1 - i] = ((fmt >>> i) & 1) === 1;
    for (let i = 8; i < 15; i++) grid[size - 15 + i][8] = ((fmt >>> i) & 1) === 1;
    return grid;
  };

  const penaltyScore = (grid: boolean[][]): number => {
    let score = 0;
    for (let r = 0; r < size; r++) {
      let runLen = 1;
      for (let c = 1; c < size; c++) {
        if (grid[r][c] === grid[r][c - 1]) runLen++;
        else {
          if (runLen >= 5) score += 3 + (runLen - 5);
          runLen = 1;
        }
      }
      if (runLen >= 5) score += 3 + (runLen - 5);
    }
    for (let c = 0; c < size; c++) {
      let runLen = 1;
      for (let r = 1; r < size; r++) {
        if (grid[r][c] === grid[r - 1][c]) runLen++;
        else {
          if (runLen >= 5) score += 3 + (runLen - 5);
          runLen = 1;
        }
      }
      if (runLen >= 5) score += 3 + (runLen - 5);
    }
    for (let r = 0; r < size - 1; r++) {
      for (let c = 0; c < size - 1; c++) {
        const v = grid[r][c];
        if (v === grid[r][c + 1] && v === grid[r + 1][c] && v === grid[r + 1][c + 1]) {
          score += 3;
        }
      }
    }
    return score;
  };

  let bestGrid = applyMaskAndFormat(0);
  let bestScore = penaltyScore(bestGrid);
  for (let m = 1; m < 8; m++) {
    const g = applyMaskAndFormat(m);
    const s = penaltyScore(g);
    if (s < bestScore) {
      bestScore = s;
      bestGrid = g;
    }
  }
  return bestGrid;
}

export function generateQrSvgDataUrl(text: string): string | null {
  const matrix = generateQrMatrix(text);
  if (!matrix) return null;
  const n = matrix.length;
  const quiet = 2;
  const dim = n + quiet * 2;
  let paths = "";
  for (let r = 0; r < n; r++) {
    for (let c = 0; c < n; c++) {
      if (matrix[r][c]) {
        paths += `M${c + quiet},${r + quiet}h1v1h-1z`;
      }
    }
  }
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${dim} ${dim}" shape-rendering="crispEdges"><rect width="${dim}" height="${dim}" fill="#ffffff"/><path d="${paths}" fill="#111116"/></svg>`;
  return `data:image/svg+xml;utf8,${encodeURIComponent(svg)}`;
}
