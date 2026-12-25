/**
 * Gallery-grade procedural artwork generator (SVG Data URIs) +
 * deterministic frame-accurate HTML5 Canvas animated video renderer.
 * Ensures 100% copyright-safe, zero-404, instant-loading visual richness offline & online.
 */

const artCache = new Map();

function svgToDataUrl(svg) {
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg.trim())}`;
}

function buildSceneSvg(item) {
  const w = 600;
  const aspect = item.height / Math.max(1, item.width);
  const h = Math.round(Math.max(360, Math.min(860, w * aspect)));
  const [c0, c1, c2, c3, c4] = item.palette;
  const scene = item.art?.scene || 'aurora-mesh';
  const id = item.id.replace(/[^a-z0-9]/gi, '');

  let defs = `
    <linearGradient id="bg-${id}" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="${c4}"/>
      <stop offset="55%" stop-color="${c2}"/>
      <stop offset="100%" stop-color="${c4}"/>
    </linearGradient>
    <radialGradient id="glow-${id}" cx="50%" cy="42%" r="58%">
      <stop offset="0%" stop-color="${c0}" stop-opacity="0.88"/>
      <stop offset="55%" stop-color="${c1}" stop-opacity="0.28"/>
      <stop offset="100%" stop-color="${c4}" stop-opacity="0"/>
    </radialGradient>
    <filter id="blur-${id}" x="-20%" y="-20%" width="140%" height="140%">
      <feGaussianBlur stdDeviation="24"/>
    </filter>
    <filter id="soft-${id}" x="-20%" y="-20%" width="140%" height="140%">
      <feGaussianBlur stdDeviation="10"/>
    </filter>
  `;

  let body = '';

  switch (scene) {
    case 'torii-dusk': {
      body = `
        <rect width="${w}" height="${h}" fill="url(#bg-${id})"/>
        <circle cx="${w * 0.5}" cy="${h * 0.36}" r="${w * 0.28}" fill="${c0}" opacity="0.24" filter="url(#blur-${id})"/>
        <circle cx="${w * 0.5}" cy="${h * 0.36}" r="${w * 0.19}" fill="${c0}"/>
        <circle cx="${w * 0.5}" cy="${h * 0.36}" r="${w * 0.155}" fill="${c3}" opacity="0.32"/>
        <!-- Misty distant ridges -->
        <path d="M0 ${h * 0.64} Q${w * 0.25} ${h * 0.52} ${w * 0.52} ${h * 0.60} T${w} ${h * 0.56} L${w} ${h} L0 ${h}Z" fill="${c2}" opacity="0.85"/>
        <path d="M0 ${h * 0.76} Q${w * 0.35} ${h * 0.68} ${w * 0.72} ${h * 0.75} T${w} ${h * 0.72} L${w} ${h} L0 ${h}Z" fill="${c4}"/>
        <!-- Torii Gate Silhouette -->
        <path d="M${w * 0.14} ${h * 0.30} Q${w * 0.5} ${h * 0.355} ${w * 0.86} ${h * 0.30} L${w * 0.84} ${h * 0.34} Q${w * 0.5} ${h * 0.388} ${w * 0.16} ${h * 0.34}Z" fill="${c0}"/>
        <rect x="${w * 0.21}" y="${h * 0.395}" width="${w * 0.58}" height="${h * 0.028}" rx="4" fill="${c1}"/>
        <rect x="${w * 0.27}" y="${h * 0.34}" width="${w * 0.048}" height="${h * 0.48}" fill="${c1}"/>
        <rect x="${w * 0.682}" y="${h * 0.34}" width="${w * 0.048}" height="${h * 0.48}" fill="${c1}"/>
        <rect x="${w * 0.48}" y="${h * 0.355}" width="${w * 0.04}" height="${h * 0.065}" fill="${c4}"/>
        <!-- Mist ribbons -->
        <ellipse cx="${w * 0.5}" cy="${h * 0.78}" rx="${w * 0.55}" ry="${h * 0.055}" fill="${c3}" opacity="0.14" filter="url(#soft-${id})"/>
        <rect x="${w * 0.34}" y="${h * 0.84}" width="${w * 0.32}" height="5" rx="2" fill="${c0}" opacity="0.5"/>
        <rect x="${w * 0.30}" y="${h * 0.88}" width="${w * 0.40}" height="5" rx="2" fill="${c0}" opacity="0.32"/>
      `;
      break;
    }
    case 'brutalist-shaft': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <!-- Concrete walls -->
        <polygon points="0,0 ${w * 0.48},0 ${w * 0.38},${h} 0,${h}" fill="${c3}"/>
        <polygon points="${w * 0.48},0 ${w},0 ${w},${h * 0.78} ${w * 0.38},${h}" fill="${c2}"/>
        <!-- Diagonal volumetric light shaft -->
        <polygon points="${w * 0.52},0 ${w * 0.84},0 ${w * 0.46},${h} ${w * 0.14},${h}" fill="${c0}" opacity="0.72"/>
        <polygon points="${w * 0.56},0 ${w * 0.76},0 ${w * 0.40},${h} ${w * 0.22},${h}" fill="#ffffff" opacity="0.38" filter="url(#soft-${id})"/>
        <!-- Floor plane & geometric shadows -->
        <polygon points="0,${h * 0.76} ${w},${h * 0.76} ${w},${h} 0,${h}" fill="${c4}" opacity="0.65"/>
        <polygon points="${w * 0.19},${h * 0.76} ${w * 0.54},${h * 0.76} ${w * 0.44},${h} ${w * 0.10},${h}" fill="${c0}" opacity="0.52"/>
        <!-- Concrete formwork joints -->
        <g stroke="#ffffff" stroke-opacity="0.08" stroke-width="1.2">
          <line x1="0" y1="${h * 0.25}" x2="${w}" y2="${h * 0.25}"/>
          <line x1="0" y1="${h * 0.5}" x2="${w}" y2="${h * 0.5}"/>
          <line x1="${w * 0.24}" y1="0" x2="${w * 0.18}" y2="${h}"/>
        </g>
      `;
      break;
    }
    case 'swiss-poster': {
      body = `
        <rect width="${w}" height="${h}" fill="${c1}"/>
        <!-- 12-column hairline Swiss grid -->
        <g stroke="${c2}" stroke-opacity="0.09" stroke-width="1">
          ${Array.from({ length: 7 }, (_, i) => `<line x1="${(w / 6) * i}" y1="0" x2="${(w / 6) * i}" y2="${h}"/>`).join('')}
          ${Array.from({ length: 9 }, (_, i) => `<line x1="0" y1="${(h / 8) * i}" x2="${w}" y2="${(h / 8) * i}"/>`).join('')}
        </g>
        <circle cx="${w * 0.62}" cy="${h * 0.40}" r="${w * 0.34}" fill="${c0}"/>
        <circle cx="${w * 0.36}" cy="${h * 0.56}" r="${w * 0.16}" fill="${c2}" opacity="0.92"/>
        <rect x="${w * 0.08}" y="${h * 0.08}" width="${w * 0.36}" height="10" fill="${c2}"/>
        <rect x="${w * 0.08}" y="${h * 0.115}" width="${w * 0.22}" height="5" fill="${c0}"/>
        <text x="${w * 0.08}" y="${h * 0.84}" font-family="system-ui, -apple-system, sans-serif" font-weight="800" font-size="148" letter-spacing="-8" fill="${c2}">84</text>
        <text x="${w * 0.52}" y="${h * 0.80}" font-family="system-ui, sans-serif" font-weight="600" font-size="18" letter-spacing="2" fill="${c2}">KUNSTHALLE</text>
        <text x="${w * 0.52}" y="${h * 0.84}" font-family="system-ui, sans-serif" font-weight="500" font-size="14" letter-spacing="1.5" fill="${c2}" opacity="0.68">ZURICH · 1984</text>
        <rect x="${w * 0.52}" y="${h * 0.87}" width="${w * 0.38}" height="8" fill="${c3}"/>
      `;
      break;
    }
    case 'neon-alley': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <rect width="${w}" height="${h * 0.62}" fill="url(#bg-${id})"/>
        <!-- Perspective alley walls -->
        <polygon points="0,0 ${w * 0.36},${h * 0.32} ${w * 0.36},${h * 0.68} 0,${h * 0.92}" fill="#0d0d1d"/>
        <polygon points="${w},0 ${w * 0.64},${h * 0.32} ${w * 0.64},${h * 0.68} ${w},${h * 0.92}" fill="#111026"/>
        <!-- Neon signs -->
        <rect x="${w * 0.08}" y="${h * 0.14}" width="${w * 0.14}" height="${h * 0.26}" rx="8" fill="${c0}" opacity="0.22" filter="url(#soft-${id})"/>
        <rect x="${w * 0.10}" y="${h * 0.16}" width="${w * 0.10}" height="${h * 0.22}" rx="6" fill="none" stroke="${c0}" stroke-width="4"/>
        <rect x="${w * 0.78}" y="${h * 0.18}" width="${w * 0.13}" height="${h * 0.20}" rx="8" fill="${c1}" opacity="0.24" filter="url(#soft-${id})"/>
        <rect x="${w * 0.80}" y="${h * 0.20}" width="${w * 0.09}" height="${h * 0.16}" rx="6" fill="none" stroke="${c1}" stroke-width="4"/>
        <!-- Distant golden lantern haze -->
        <circle cx="${w * 0.5}" cy="${h * 0.50}" r="${w * 0.12}" fill="${c3}" opacity="0.34" filter="url(#blur-${id})"/>
        <circle cx="${w * 0.5}" cy="${h * 0.50}" r="${w * 0.04}" fill="${c3}"/>
        <!-- Wet asphalt neon reflections -->
        <rect x="0" y="${h * 0.66}" width="${w}" height="${h * 0.34}" fill="#070711"/>
        <g opacity="0.72" filter="url(#soft-${id})">
          <rect x="${w * 0.18}" y="${h * 0.69}" width="${w * 0.14}" height="${h * 0.25}" rx="12" fill="${c0}" opacity="0.45"/>
          <rect x="${w * 0.68}" y="${h * 0.70}" width="${w * 0.14}" height="${h * 0.24}" rx="12" fill="${c1}" opacity="0.45"/>
          <rect x="${w * 0.46}" y="${h * 0.68}" width="${w * 0.08}" height="${h * 0.28}" rx="10" fill="${c3}" opacity="0.5"/>
        </g>
        <!-- Rain streaks -->
        <g stroke="#ffffff" stroke-opacity="0.16" stroke-width="1">
          ${Array.from({ length: 18 }, (_, i) => `<line x1="${(i * 37) % w}" y1="${(i * 53) % h}" x2="${((i * 37) % w) - 10}" y2="${((i * 53) % h) + 52}"/>`).join('')}
        </g>
      `;
      break;
    }
    case 'liquid-glass-ui': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <circle cx="${w * 0.25}" cy="${h * 0.30}" r="180" fill="${c0}" opacity="0.42" filter="url(#blur-${id})"/>
        <circle cx="${w * 0.78}" cy="${h * 0.68}" r="170" fill="${c1}" opacity="0.36" filter="url(#blur-${id})"/>
        <!-- Floating Liquid Glass capsules -->
        <rect x="64" y="${h * 0.16}" width="${w - 128}" height="68" rx="34" fill="#ffffff" fill-opacity="0.10" stroke="#ffffff" stroke-opacity="0.38" stroke-width="1.5"/>
        <rect x="78" y="${h * 0.16 + 12}" width="110" height="44" rx="22" fill="#ffffff" fill-opacity="0.18" stroke="#ffffff" stroke-opacity="0.28"/>
        <circle cx="${w - 104}" cy="${h * 0.16 + 34}" r="18" fill="${c0}"/>
        <!-- Center Glass Sheet -->
        <rect x="64" y="${h * 0.38}" width="${w - 128}" height="${h * 0.42}" rx="28" fill="#181b24" fill-opacity="0.72" stroke="#ffffff" stroke-opacity="0.22" stroke-width="1.5"/>
        <rect x="92" y="${h * 0.44}" width="180" height="14" rx="7" fill="${c3}" opacity="0.9"/>
        <rect x="92" y="${h * 0.49}" width="290" height="8" rx="4" fill="${c3}" opacity="0.35"/>
        <!-- Palette bar -->
        <g transform="translate(92, ${h * 0.58})">
          <rect x="0" y="0" width="76" height="32" rx="10" fill="${c0}"/>
          <rect x="84" y="0" width="76" height="32" rx="10" fill="${c1}"/>
          <rect x="168" y="0" width="76" height="32" rx="10" fill="#f24c3d"/>
          <rect x="252" y="0" width="76" height="32" rx="10" fill="#f5b841"/>
          <rect x="336" y="0" width="76" height="32" rx="10" fill="#a855f7"/>
        </g>
        <!-- Bottom dock pill -->
        <rect x="140" y="${h * 0.85}" width="${w - 280}" height="44" rx="22" fill="#ffffff" fill-opacity="0.14" stroke="#ffffff" stroke-opacity="0.4"/>
      `;
      break;
    }
    case 'alpine-dusk': {
      body = `
        <linearGradient id="sky-${id}" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="${c4}"/>
          <stop offset="42%" stop-color="${c1}"/>
          <stop offset="70%" stop-color="${c0}"/>
          <stop offset="100%" stop-color="${c3}"/>
        </linearGradient>
        <rect width="${w}" height="${h}" fill="url(#sky-${id})"/>
        <circle cx="${w * 0.64}" cy="${h * 0.34}" r="62" fill="${c3}" opacity="0.9"/>
        <circle cx="${w * 0.64}" cy="${h * 0.34}" r="120" fill="${c0}" opacity="0.35" filter="url(#blur-${id})"/>
        <path d="M0 ${h * 0.56} L${w * 0.18} ${h * 0.42} L${w * 0.38} ${h * 0.54} L${w * 0.62} ${h * 0.38} L${w * 0.84} ${h * 0.50} L${w} ${h * 0.44} L${w} ${h} L0 ${h}Z" fill="${c2}" opacity="0.55"/>
        <path d="M0 ${h * 0.68} L${w * 0.24} ${h * 0.52} L${w * 0.48} ${h * 0.65} L${w * 0.74} ${h * 0.49} L${w} ${h * 0.62} L${w} ${h} L0 ${h}Z" fill="${c2}" opacity="0.82"/>
        <path d="M0 ${h * 0.80} L${w * 0.30} ${h * 0.64} L${w * 0.58} ${h * 0.77} L${w * 0.86} ${h * 0.66} L${w} ${h * 0.74} L${w} ${h} L0 ${h}Z" fill="${c4}"/>
      `;
      break;
    }
    case 'desert-monolith': {
      body = `
        <linearGradient id="des-${id}" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="${c3}"/>
          <stop offset="45%" stop-color="${c0}"/>
          <stop offset="100%" stop-color="${c1}"/>
        </linearGradient>
        <rect width="${w}" height="${h}" fill="url(#des-${id})"/>
        <circle cx="${w * 0.72}" cy="${h * 0.22}" r="44" fill="#fff7ed" opacity="0.82"/>
        <circle cx="${w * 0.26}" cy="${h * 0.16}" r="16" fill="#fff7ed" opacity="0.45"/>
        <!-- Volumetric dust beam -->
        <polygon points="${w * 0.32},0 ${w * 0.68},0 ${w * 0.84},${h} ${w * 0.16},${h}" fill="${c3}" opacity="0.16"/>
        <!-- Floating Obsidian Monolith -->
        <polygon points="${w * 0.41},${h * 0.22} ${w * 0.59},${h * 0.18} ${w * 0.59},${h * 0.64} ${w * 0.41},${h * 0.68}" fill="${c4}"/>
        <polygon points="${w * 0.59},${h * 0.18} ${w * 0.64},${h * 0.21} ${w * 0.64},${h * 0.66} ${w * 0.59},${h * 0.64}" fill="${c3}" opacity="0.45"/>
        <!-- Dunes -->
        <path d="M0 ${h * 0.72} Q${w * 0.32} ${h * 0.64} ${w * 0.62} ${h * 0.74} T${w} ${h * 0.70} L${w} ${h} L0 ${h}Z" fill="${c1}"/>
        <path d="M0 ${h * 0.84} Q${w * 0.42} ${h * 0.76} ${w * 0.78} ${h * 0.85} T${w} ${h * 0.82} L${w} ${h} L0 ${h}Z" fill="${c3}" opacity="0.28"/>
        <path d="M0 ${h * 0.88} Q${w * 0.35} ${h * 0.82} ${w * 0.74} ${h * 0.90} T${w} ${h * 0.87} L${w} ${h} L0 ${h}Z" fill="${c4}"/>
      `;
      break;
    }
    case 'bauhaus-facade': {
      body = `
        <rect width="${w}" height="${h}" fill="${c3}"/>
        <rect x="44" y="44" width="${w * 0.44}" height="${h * 0.42}" fill="${c0}"/>
        <rect x="${w * 0.52}" y="44" width="${w * 0.40}" height="${h * 0.20}" fill="${c1}"/>
        <circle cx="${w * 0.72}" cy="${h * 0.48}" r="${w * 0.16}" fill="${c2}"/>
        <rect x="44" y="${h * 0.52}" width="${w * 0.20}" height="${h * 0.40}" fill="${c4}"/>
        <rect x="${w * 0.30}" y="${h * 0.68}" width="${w * 0.62}" height="${h * 0.24}" fill="${c4}" opacity="0.9"/>
        <circle cx="${w * 0.26}" cy="${h * 0.26}" r="${w * 0.10}" fill="${c3}"/>
        <line x1="44" y1="${h * 0.50}" x2="${w - 44}" y2="${h * 0.50}" stroke="${c4}" stroke-width="6"/>
      `;
      break;
    }
    case 'biolum-fern': {
      const fronds = Array.from({ length: 11 }, (_, i) => {
        const y = h * 0.20 + i * (h * 0.06);
        const span = Math.sin((i / 10) * Math.PI) * (w * 0.34) + 34;
        return `
          <path d="M${w / 2} ${y + 18} Q${w / 2 - span * 0.55} ${y - 12} ${w / 2 - span} ${y + 10}" fill="none" stroke="${c1}" stroke-width="7" stroke-linecap="round" opacity="0.88"/>
          <path d="M${w / 2} ${y + 18} Q${w / 2 + span * 0.55} ${y - 12} ${w / 2 + span} ${y + 10}" fill="none" stroke="${c0}" stroke-width="7" stroke-linecap="round" opacity="0.88"/>
        `;
      }).join('');
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <ellipse cx="${w / 2}" cy="${h * 0.48}" rx="${w * 0.34}" ry="${h * 0.38}" fill="${c0}" opacity="0.22" filter="url(#blur-${id})"/>
        <line x1="${w / 2}" y1="${h * 0.14}" x2="${w / 2}" y2="${h * 0.88}" stroke="${c3}" stroke-width="5" stroke-linecap="round"/>
        ${fronds}
        <circle cx="${w * 0.28}" cy="${h * 0.26}" r="5" fill="${c3}"/>
        <circle cx="${w * 0.74}" cy="${h * 0.34}" r="4" fill="${c3}" opacity="0.8"/>
        <circle cx="${w * 0.68}" cy="${h * 0.72}" r="6" fill="${c1}" opacity="0.7"/>
      `;
      break;
    }
    case 'ceramic-vessel': {
      body = `
        <linearGradient id="pot-${id}" x1="0" y1="0" x2="1" y2="0.2">
          <stop offset="0%" stop-color="${c3}"/>
          <stop offset="44%" stop-color="${c0}"/>
          <stop offset="80%" stop-color="${c1}"/>
          <stop offset="100%" stop-color="${c2}"/>
        </linearGradient>
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <polygon points="0,0 ${w * 0.56},0 ${w * 0.26},${h} 0,${h}" fill="${c2}" opacity="0.32"/>
        <!-- Table plane -->
        <rect x="0" y="${h * 0.76}" width="${w}" height="${h * 0.24}" fill="#1d1817"/>
        <ellipse cx="${w * 0.56}" cy="${h * 0.79}" rx="${w * 0.25}" ry="22" fill="#070606" opacity="0.8"/>
        <!-- Stoneware vessel -->
        <path d="M${w * 0.41} ${h * 0.24} L${w * 0.59} ${h * 0.24} L${w * 0.57} ${h * 0.34} C${w * 0.72} ${h * 0.42} ${w * 0.72} ${h * 0.68} ${w * 0.58} ${h * 0.78} L${w * 0.42} ${h * 0.78} C${w * 0.28} ${h * 0.68} ${w * 0.28} ${h * 0.42} ${w * 0.43} ${h * 0.34} Z" fill="url(#pot-${id})"/>
        <ellipse cx="${w * 0.5}" cy="${h * 0.24}" rx="${w * 0.09}" ry="11" fill="${c2}"/>
      `;
      break;
    }
    case 'crest-blueprint': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <g stroke="${c2}" stroke-opacity="0.12" stroke-width="1">
          ${Array.from({ length: 13 }, (_, i) => `<line x1="${i * 50}" y1="0" x2="${i * 50}" y2="${h}"/>`).join('')}
          ${Array.from({ length: 10 }, (_, i) => `<line x1="0" y1="${i * 50}" x2="${w}" y2="${i * 50}"/>`).join('')}
        </g>
        <!-- Construction circles -->
        <circle cx="${w / 2}" cy="${h / 2}" r="145" fill="none" stroke="${c2}" stroke-opacity="0.35" stroke-dasharray="6 5"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="94" fill="none" stroke="${c0}" stroke-opacity="0.45"/>
        <line x1="80" y1="${h / 2}" x2="${w - 80}" y2="${h / 2}" stroke="${c2}" stroke-opacity="0.25"/>
        <line x1="${w / 2}" y1="40" x2="${w / 2}" y2="${h - 40}" stroke="${c2}" stroke-opacity="0.25"/>
        <!-- Vermilion Suzaku Mark -->
        <path d="M${w / 2} ${h / 2 - 110} C${w / 2 + 88} ${h / 2 - 58} ${w / 2 + 100} ${h / 2 + 46} ${w / 2} ${h / 2 + 114} C${w / 2 - 100} ${h / 2 + 46} ${w / 2 - 88} ${h / 2 - 58} ${w / 2} ${h / 2 - 110}Z" fill="${c0}" opacity="0.22" stroke="${c0}" stroke-width="4"/>
        <path d="M${w / 2 - 108} ${h / 2 - 6} Q${w / 2} ${h / 2 + 42} ${w / 2 + 108} ${h / 2 - 6}" fill="none" stroke="${c1}" stroke-width="5" stroke-linecap="round"/>
        <text x="48" y="${h - 32}" font-family="ui-monospace, monospace" font-size="13" fill="${c2}" opacity="0.6">SUZAKU CREST · φ = 1.618 · R145</text>
      `;
      break;
    }
    case 'cedar-forest': {
      const trunks = [0.08, 0.20, 0.34, 0.49, 0.63, 0.77, 0.90]
        .map((px, i) => {
          const tw = 24 + (i % 3) * 14;
          const op = 0.45 + (i % 3) * 0.22;
          return `<rect x="${w * px - tw / 2}" y="0" width="${tw}" height="${h}" fill="${c4}" opacity="${op}"/>`;
        })
        .join('');
      body = `
        <linearGradient id="fog-${id}" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="${c3}"/>
          <stop offset="50%" stop-color="${c2}"/>
          <stop offset="100%" stop-color="${c4}"/>
        </linearGradient>
        <rect width="${w}" height="${h}" fill="url(#fog-${id})"/>
        <ellipse cx="${w * 0.5}" cy="${h * 0.32}" rx="${w * 0.45}" ry="${h * 0.25}" fill="${c0}" opacity="0.35" filter="url(#blur-${id})"/>
        ${trunks}
        <rect x="0" y="${h * 0.56}" width="${w}" height="${h * 0.18}" fill="${c1}" opacity="0.18" filter="url(#blur-${id})"/>
      `;
      break;
    }
    case 'woodblock-wave': {
      body = `
        <rect width="${w}" height="${h}" fill="${c3}"/>
        <circle cx="${w * 0.74}" cy="${h * 0.28}" r="74" fill="${c2}"/>
        <path d="M-20 ${h * 0.78} C${w * 0.14} ${h * 0.26} ${w * 0.48} ${h * 0.18} ${w * 0.54} ${h * 0.44} C${w * 0.42} ${h * 0.34} ${w * 0.28} ${h * 0.46} ${w * 0.34} ${h * 0.66} C${w * 0.52} ${h * 0.52} ${w * 0.76} ${h * 0.52} ${w + 20} ${h * 0.72} L${w + 20} ${h} L-20 ${h}Z" fill="${c0}"/>
        <path d="M-20 ${h * 0.88} Q${w * 0.25} ${h * 0.66} ${w * 0.56} ${h * 0.80} T${w + 20} ${h * 0.76} L${w + 20} ${h} L-20 ${h}Z" fill="${c4}"/>
        <path d="M${w * 0.16} ${h * 0.48} Q${w * 0.36} ${h * 0.22} ${w * 0.52} ${h * 0.42}" fill="none" stroke="${c1}" stroke-width="10" stroke-linecap="round"/>
        <circle cx="${w * 0.56}" cy="${h * 0.36}" r="7" fill="${c3}"/>
        <circle cx="${w * 0.60}" cy="${h * 0.42}" r="5" fill="${c3}"/>
      `;
      break;
    }
    case 'oklab-chart': {
      const swatches = [
        ['#f24c3d', '#f97316', '#e5be48', '#10b981', '#0d9488', '#38bdf8', '#6366f1', '#a855f7'],
        ['#be123c', '#c2410c', '#b47b08', '#047857', '#0f766e', '#0284c7', '#4338ca', '#7e22ce'],
        ['#fda4af', '#fdba74', '#fde68a', '#6ee7b7', '#5eead4', '#7dd3fc', '#a5b4fc', '#d8b4fe'],
      ];
      let cells = '';
      swatches.forEach((row, r) => {
        row.forEach((hex, c) => {
          cells += `<rect x="${42 + c * 66}" y="${72 + r * 86}" width="58" height="74" rx="12" fill="${hex}"/>`;
        });
      });
      body = `
        <rect width="${w}" height="${h}" fill="#0d0e13"/>
        <text x="42" y="48" font-family="ui-monospace, monospace" font-size="14" fill="#f4f4f6" opacity="0.72">OKLAB PERCEPTUAL GAMUT · ΔE INDEX</text>
        ${cells}
        <path d="M42 ${h - 48} Q${w * 0.32} ${h - 92} ${w * 0.62} ${h - 48} T${w - 42} ${h - 62}" fill="none" stroke="#ffffff" stroke-opacity="0.35" stroke-width="2"/>
      `;
      break;
    }
    case 'glass-pavilion': {
      body = `
        <linearGradient id="twi-${id}" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="${c4}"/>
          <stop offset="52%" stop-color="${c1}"/>
          <stop offset="100%" stop-color="${c4}"/>
        </linearGradient>
        <rect width="${w}" height="${h}" fill="url(#twi-${id})"/>
        <!-- Glowing interior pavilion -->
        <rect x="${w * 0.16}" y="${h * 0.28}" width="${w * 0.68}" height="${h * 0.28}" fill="${c2}" opacity="0.88"/>
        <rect x="${w * 0.14}" y="${h * 0.26}" width="${w * 0.72}" height="10" fill="${c4}"/>
        <line x1="${w * 0.38}" y1="${h * 0.28}" x2="${w * 0.38}" y2="${h * 0.56}" stroke="${c4}" stroke-width="6"/>
        <line x1="${w * 0.62}" y1="${h * 0.28}" x2="${w * 0.62}" y2="${h * 0.56}" stroke="${c4}" stroke-width="6"/>
        <!-- Water reflection -->
        <rect x="0" y="${h * 0.56}" width="${w}" height="${h * 0.44}" fill="${c4}" opacity="0.78"/>
        <rect x="${w * 0.16}" y="${h * 0.58}" width="${w * 0.68}" height="${h * 0.24}" fill="${c2}" opacity="0.34" filter="url(#soft-${id})"/>
        <g stroke="${c0}" stroke-opacity="0.28" stroke-width="1.5">
          <line x1="${w * 0.12}" y1="${h * 0.66}" x2="${w * 0.88}" y2="${h * 0.66}"/>
          <line x1="${w * 0.18}" y1="${h * 0.74}" x2="${w * 0.82}" y2="${h * 0.74}"/>
          <line x1="${w * 0.24}" y1="${h * 0.82}" x2="${w * 0.76}" y2="${h * 0.82}"/>
        </g>
      `;
      break;
    }
    case 'astrolabe': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="220" fill="${c2}" opacity="0.55"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="210" fill="none" stroke="${c0}" stroke-width="2.5"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="184" fill="none" stroke="${c1}" stroke-width="1.5" stroke-dasharray="4 6"/>
        <circle cx="${w / 2}" cy="${h / 2 - 26}" r="128" fill="none" stroke="${c0}" stroke-width="2"/>
        <circle cx="${w / 2 + 24}" cy="${h / 2 + 18}" r="94" fill="none" stroke="${c0}" stroke-width="1.6" opacity="0.78"/>
        <line x1="${w / 2}" y1="68" x2="${w / 2}" y2="${h - 68}" stroke="${c0}" stroke-opacity="0.45"/>
        <line x1="68" y1="${h / 2}" x2="${w - 68}" y2="${h / 2}" stroke="${c0}" stroke-opacity="0.45"/>
        <line x1="140" y1="140" x2="${w - 140}" y2="${h - 140}" stroke="${c0}" stroke-width="2"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="14" fill="${c0}"/>
        <circle cx="${w / 2 + 96}" cy="${h / 2 - 86}" r="6" fill="${c3}"/>
        <circle cx="${w / 2 - 110}" cy="${h / 2 + 64}" r="5" fill="${c3}"/>
      `;
      break;
    }
    case 'origami-crane': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <circle cx="${w * 0.56}" cy="${h * 0.42}" r="190" fill="${c1}" opacity="0.28" filter="url(#blur-${id})"/>
        <!-- Faceted crane polygons -->
        <polygon points="${w * 0.14},${h * 0.46} ${w * 0.48},${h * 0.36} ${w * 0.44},${h * 0.56}" fill="${c0}"/>
        <polygon points="${w * 0.48},${h * 0.36} ${w * 0.84},${h * 0.22} ${w * 0.56},${h * 0.54}" fill="#e2e8f0"/>
        <polygon points="${w * 0.44},${h * 0.56} ${w * 0.56},${h * 0.54} ${w * 0.68},${h * 0.78}" fill="${c3}"/>
        <polygon points="${w * 0.44},${h * 0.56} ${w * 0.24},${h * 0.66} ${w * 0.56},${h * 0.54}" fill="${c2}"/>
        <!-- Vermilion rim-light accent -->
        <polyline points="${w * 0.14},${h * 0.46} ${w * 0.48},${h * 0.36} ${w * 0.84},${h * 0.22}" fill="none" stroke="${c1}" stroke-width="5" stroke-linecap="round" stroke-linejoin="round"/>
      `;
      break;
    }
    case 'aurora-mesh': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <ellipse cx="${w * 0.28}" cy="${h * 0.36}" rx="230" ry="130" fill="${c0}" opacity="0.58" filter="url(#blur-${id})"/>
        <ellipse cx="${w * 0.68}" cy="${h * 0.44}" rx="210" ry="120" fill="${c1}" opacity="0.54" filter="url(#blur-${id})"/>
        <ellipse cx="${w * 0.50}" cy="${h * 0.72}" rx="240" ry="110" fill="${c2}" opacity="0.55" filter="url(#blur-${id})"/>
        <path d="M0 ${h * 0.56} Q${w * 0.30} ${h * 0.34} ${w * 0.60} ${h * 0.56} T${w} ${h * 0.46}" fill="none" stroke="#ffffff" stroke-opacity="0.28" stroke-width="2"/>
        <path d="M0 ${h * 0.66} Q${w * 0.35} ${h * 0.44} ${w * 0.68} ${h * 0.66} T${w} ${h * 0.58}" fill="none" stroke="#ffffff" stroke-opacity="0.16" stroke-width="1.5"/>
      `;
      break;
    }
    case 'neon-bokeh': {
      const discs = [
        [0.18, 0.28, 56, c0, 0.55],
        [0.42, 0.46, 78, c1, 0.48],
        [0.74, 0.30, 66, c2, 0.55],
        [0.64, 0.68, 86, c3, 0.45],
        [0.26, 0.74, 62, c1, 0.42],
        [0.84, 0.66, 48, c0, 0.58],
        [0.50, 0.22, 34, '#ffffff', 0.38],
      ]
        .map(
          ([px, py, r, col, op]) =>
            `<ellipse cx="${w * px}" cy="${h * py}" rx="${r * 0.78}" ry="${r}" fill="${col}" opacity="${op}" filter="url(#soft-${id})"/><ellipse cx="${w * px}" cy="${h * py}" rx="${r * 0.74}" ry="${r * 0.96}" fill="none" stroke="${col}" stroke-opacity="0.55" stroke-width="2"/>`
        )
        .join('');
      body = `<rect width="${w}" height="${h}" fill="${c4}"/>${discs}`;
      break;
    }
    case 'spiral-stair': {
      const steps = Array.from({ length: 14 }, (_, i) => {
        const r = 240 - i * 15;
        const angle = i * 26;
        const shade = i % 2 === 0 ? c0 : c1;
        return `<g transform="rotate(${angle} ${w / 2} ${h / 2})"><path d="M${w / 2} ${h / 2} L${w / 2 + r} ${h / 2} A${r} ${r} 0 0 1 ${w / 2 + r * 0.86} ${h / 2 + r * 0.5} Z" fill="${shade}" opacity="${0.92 - i * 0.05}"/></g>`;
      }).join('');
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        ${steps}
        <circle cx="${w / 2}" cy="${h / 2}" r="42" fill="${c4}"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="22" fill="#040406"/>
      `;
      break;
    }
    case 'iso-crates': {
      const tile = (cx, cy, top, left, right, label) => `
        <polygon points="${cx},${cy - 44} ${cx + 76},${cy} ${cx},${cy + 44} ${cx - 76},${cy}" fill="${top}"/>
        <polygon points="${cx - 76},${cy} ${cx},${cy + 44} ${cx},${cy + 88} ${cx - 76},${cy + 44}" fill="${left}"/>
        <polygon points="${cx + 76},${cy} ${cx},${cy + 44} ${cx},${cy + 88} ${cx + 76},${cy + 44}" fill="${right}"/>
        <text x="${cx}" y="${cy + 5}" text-anchor="middle" font-family="ui-monospace, monospace" font-size="12" font-weight="700" fill="#ffffff">${label}</text>
      `;
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <line x1="${w * 0.30}" y1="${h * 0.44}" x2="${w * 0.70}" y2="${h * 0.44}" stroke="${c2}" stroke-opacity="0.4" stroke-width="2" stroke-dasharray="5 5"/>
        ${tile(w * 0.5, h * 0.28, c1, '#b83227', '#8c221a', 'SUZAKU')}
        ${tile(w * 0.28, h * 0.56, c0, '#1d4ed8', '#1e3a8a', 'INDEX')}
        ${tile(w * 0.72, h * 0.56, c2, '#0f766e', '#115e59', 'SQLITE')}
      `;
      break;
    }
    case 'crimson-moon': {
      body = `
        <rect width="${w}" height="${h}" fill="${c2}"/>
        <circle cx="${w * 0.54}" cy="${h * 0.38}" r="142" fill="${c1}"/>
        <circle cx="${w * 0.54}" cy="${h * 0.38}" r="168" fill="${c0}" opacity="0.22" filter="url(#soft-${id})"/>
        <!-- Sumi-e ink branch -->
        <path d="M-10 ${h * 0.62} Q${w * 0.34} ${h * 0.48} ${w * 0.76} ${h * 0.34}" fill="none" stroke="${c4}" stroke-width="18" stroke-linecap="round"/>
        <path d="M${w * 0.32} ${h * 0.49} Q${w * 0.46} ${h * 0.36} ${w * 0.54} ${h * 0.26}" fill="none" stroke="${c4}" stroke-width="9" stroke-linecap="round"/>
        <path d="M${w * 0.48} ${h * 0.43} Q${w * 0.64} ${h * 0.47} ${w * 0.82} ${h * 0.44}" fill="none" stroke="${c4}" stroke-width="8" stroke-linecap="round"/>
        <rect x="44" y="${h - 110}" width="32" height="58" rx="4" fill="${c0}"/>
      `;
      break;
    }
    case 'ocean-swell': {
      const waves = Array.from({ length: 8 }, (_, i) => {
        const y = i * (h / 7);
        return `<path d="M-20 ${y} Q${w * 0.28} ${y - 26} ${w * 0.56} ${y + 12} T${w + 20} ${y - 8}" fill="none" stroke="${i % 2 === 0 ? c2 : c1}" stroke-width="${i % 2 === 0 ? 4 : 18}" stroke-opacity="${i % 2 === 0 ? 0.55 : 0.38}"/>`;
      }).join('');
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <rect width="${w}" height="${h}" fill="${c0}" opacity="0.32"/>
        ${waves}
      `;
      break;
    }
    case 'vault-phoenix': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <circle cx="${w * 0.5}" cy="${h * 0.46}" r="185" fill="${c0}" opacity="0.45" filter="url(#blur-${id})"/>
        <path d="M${w * 0.5} ${h * 0.14} C${w * 0.76} ${h * 0.26} ${w * 0.88} ${h * 0.54} ${w * 0.5} ${h * 0.86} C${w * 0.12} ${h * 0.54} ${w * 0.24} ${h * 0.26} ${w * 0.5} ${h * 0.14}Z" fill="${c0}" opacity="0.88"/>
        <path d="M${w * 0.5} ${h * 0.26} C${w * 0.66} ${h * 0.36} ${w * 0.72} ${h * 0.54} ${w * 0.5} ${h * 0.74} C${w * 0.28} ${h * 0.54} ${w * 0.34} ${h * 0.36} ${w * 0.5} ${h * 0.26}Z" fill="${c1}"/>
        <text x="36" y="${h - 28}" font-family="ui-monospace, monospace" font-size="13" fill="${c1}" opacity="0.85">CLIENT VAULT · CONFIDENTIAL KEY ART</text>
      `;
      break;
    }
    case 'vault-dieline': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <g stroke="${c0}" stroke-width="2" fill="none">
          <rect x="90" y="70" width="200" height="170"/>
          <rect x="290" y="70" width="120" height="170"/>
          <rect x="410" y="70" width="100" height="170"/>
          <path d="M90 70 L110 26 L270 26 L290 70" stroke-dasharray="6 4"/>
          <path d="M90 240 L110 310 L270 310 L290 240" stroke-dasharray="6 4"/>
        </g>
        <text x="112" y="164" font-family="ui-monospace, monospace" font-size="16" fill="${c1}">FRONT SLEEVE · 180mm</text>
        <text x="36" y="${h - 28}" font-family="ui-monospace, monospace" font-size="12" fill="${c0}" opacity="0.75">FOIL DIE SPEC · VAULT LOCKED</text>
      `;
      break;
    }
    case 'vault-rig': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <polygon points="80,90 ${w / 2},${h / 2} 190,60" fill="${c0}" opacity="0.32"/>
        <polygon points="${w - 80},90 ${w / 2},${h / 2} ${w - 190},60" fill="${c1}" opacity="0.32"/>
        <polygon points="${w / 2},${h - 70} ${w / 2 - 90},${h / 2} ${w / 2 + 90},${h / 2}" fill="${c2}" opacity="0.28"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="44" fill="none" stroke="#ffffff" stroke-opacity="0.65" stroke-width="2"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="14" fill="#ffffff"/>
      `;
      break;
    }
    case 'vault-tokens': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <rect x="44" y="48" width="160" height="190" rx="18" fill="${c0}"/>
        <rect x="220" y="48" width="160" height="190" rx="18" fill="${c1}"/>
        <rect x="396" y="48" width="160" height="190" rx="18" fill="${c2}"/>
        <rect x="44" y="256" width="512" height="90" rx="16" fill="${c3}"/>
        <text x="64" y="308" font-family="ui-monospace, monospace" font-size="15" fill="#f8fafc">2027 EMBARGOED COLORWAY TOKENS</text>
      `;
      break;
    }
    case 'anim-ribbon': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <ellipse cx="${w * 0.5}" cy="${h * 0.5}" rx="230" ry="110" fill="${c0}" opacity="0.34" filter="url(#blur-${id})"/>
        <path d="M-20 ${h * 0.62} C${w * 0.24} ${h * 0.14} ${w * 0.52} ${h * 0.88} ${w + 20} ${h * 0.34}" fill="none" stroke="${c0}" stroke-width="26" stroke-linecap="round"/>
        <path d="M-20 ${h * 0.62} C${w * 0.24} ${h * 0.14} ${w * 0.52} ${h * 0.88} ${w + 20} ${h * 0.34}" fill="none" stroke="${c2}" stroke-width="6" stroke-linecap="round"/>
        <path d="M-20 ${h * 0.44} C${w * 0.28} ${h * 0.86} ${w * 0.62} ${h * 0.18} ${w + 20} ${h * 0.58}" fill="none" stroke="${c1}" stroke-width="14" stroke-opacity="0.72"/>
      `;
      break;
    }
    case 'anim-pendulum': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <path d="M${w * 0.22} ${h * 0.66} Q${w * 0.5} ${h * 0.84} ${w * 0.78} ${h * 0.66}" fill="none" stroke="${c0}" stroke-width="3" stroke-dasharray="6 8" opacity="0.6"/>
        <line x1="${w * 0.5}" y1="24" x2="${w * 0.70}" y2="${h * 0.68}" stroke="${c3}" stroke-width="2.5" opacity="0.75"/>
        <circle cx="${w * 0.70}" cy="${h * 0.68}" r="22" fill="${c1}"/>
        <circle cx="${w * 0.70}" cy="${h * 0.68}" r="42" fill="${c1}" opacity="0.28" filter="url(#soft-${id})"/>
        <circle cx="${w * 0.50}" cy="${h * 0.75}" r="8" fill="${c0}" opacity="0.5"/>
        <circle cx="${w * 0.34}" cy="${h * 0.71}" r="6" fill="${c0}" opacity="0.32"/>
      `;
      break;
    }
    case 'anim-orbit': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="210" fill="none" stroke="${c2}" stroke-opacity="0.32" stroke-width="1.5"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="142" fill="none" stroke="${c0}" stroke-opacity="0.45" stroke-width="1.5"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="76" fill="none" stroke="${c1}" stroke-opacity="0.55" stroke-width="1.5"/>
        <circle cx="${w / 2}" cy="${h / 2}" r="36" fill="${c0}"/>
        <circle cx="${w / 2 + 142}" cy="${h / 2}" r="14" fill="${c1}"/>
        <circle cx="${w / 2 - 148}" cy="${h / 2 - 148}" r="12" fill="${c2}"/>
      `;
      break;
    }
    case 'anim-kinetic': {
      body = `
        <rect width="${w}" height="${h}" fill="${c2}"/>
        <rect x="44" y="54" width="${w * 0.68}" height="52" rx="8" fill="${c0}"/>
        <rect x="44" y="128" width="${w * 0.84}" height="52" rx="8" fill="${c1}"/>
        <rect x="44" y="202" width="${w * 0.54}" height="52" rx="8" fill="${c3}"/>
        <text x="64" y="90" font-family="system-ui, sans-serif" font-weight="800" font-size="28" fill="#ffffff">SUZAKU · 120 BPM</text>
        <text x="64" y="164" font-family="system-ui, sans-serif" font-weight="800" font-size="28" fill="${c2}">FRAME-ACCURATE A–B</text>
      `;
      break;
    }
    case 'anim-ripples': {
      body = `
        <rect width="${w}" height="${h}" fill="${c4}"/>
        <circle cx="${w * 0.42}" cy="${h * 0.46}" r="58" fill="none" stroke="${c0}" stroke-width="3" opacity="0.85"/>
        <circle cx="${w * 0.42}" cy="${h * 0.46}" r="118" fill="none" stroke="${c1}" stroke-width="2.5" opacity="0.55"/>
        <circle cx="${w * 0.42}" cy="${h * 0.46}" r="184" fill="none" stroke="${c2}" stroke-width="2" opacity="0.3"/>
        <circle cx="${w * 0.64}" cy="${h * 0.58}" r="42" fill="none" stroke="${c0}" stroke-width="2.5" opacity="0.72"/>
        <circle cx="${w * 0.64}" cy="${h * 0.58}" r="96" fill="none" stroke="${c1}" stroke-width="2" opacity="0.4"/>
      `;
      break;
    }
    default: {
      body = `
        <rect width="${w}" height="${h}" fill="url(#bg-${id})"/>
        <circle cx="${w * 0.5}" cy="${h * 0.45}" r="${w * 0.34}" fill="url(#glow-${id})"/>
      `;
    }
  }

  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${w} ${h}" width="${w}" height="${h}"><defs>${defs}</defs>${body}</svg>`;
}

export function getItemArtDataUrl(item) {
  if (!item) return '';
  let cached = artCache.get(item.id);
  if (!cached) {
    cached = svgToDataUrl(buildSceneSvg(item));
    artCache.set(item.id, cached);
  }
  return cached;
}

/**
 * Deterministic frame-accurate Canvas renderer for animated MP4/GIF clips in the Unified Video Player.
 * Rendering strictly as a pure function of `timeSec` makes A–B Repeat and −1f/+1f frame stepping razor-sharp.
 */
export function renderAnimatedFrame(ctx, width, height, item, timeSec) {
  const scene = item?.art?.scene || 'anim-ribbon';
  const [c0, c1, c2, c3, c4] = item?.palette || ['#f24c3d', '#d92638', '#f5b841', '#1f1018', '#09090d'];
  const dur = Math.max(1, item?.duration || 10);
  const phase = (timeSec / dur) * Math.PI * 2;
  const frameNum = Math.floor(timeSec * (item?.fps || 24));

  ctx.save();
  ctx.clearRect(0, 0, width, height);
  ctx.fillStyle = c4;
  ctx.fillRect(0, 0, width, height);

  if (scene === 'anim-ribbon') {
    const grd = ctx.createRadialGradient(
      width * (0.5 + 0.12 * Math.sin(phase)),
      height * (0.5 + 0.08 * Math.cos(phase)),
      20,
      width * 0.5,
      height * 0.5,
      width * 0.52
    );
    grd.addColorStop(0, `${c0}55`);
    grd.addColorStop(1, 'rgba(0,0,0,0)');
    ctx.fillStyle = grd;
    ctx.fillRect(0, 0, width, height);

    for (let strand = 0; strand < 4; strand++) {
      ctx.beginPath();
      for (let x = 0; x <= width; x += 10) {
        const nx = x / width;
        const amp = height * (0.22 - strand * 0.03);
        const y =
          height * 0.5 +
          Math.sin(nx * Math.PI * 2.4 + phase * 2 + strand * 0.7) * amp +
          Math.cos(nx * Math.PI * 4.2 - phase * 1.5 + strand) * (amp * 0.34);
        if (x === 0) ctx.moveTo(x, y);
        else ctx.lineTo(x, y);
      }
      ctx.strokeStyle = strand === 0 ? c0 : strand === 1 ? c2 : c1;
      ctx.lineWidth = strand === 0 ? 18 : strand === 1 ? 5 : 9;
      ctx.globalAlpha = strand === 0 ? 0.92 : 0.65;
      ctx.lineCap = 'round';
      ctx.stroke();
    }
    ctx.globalAlpha = 1;
  } else if (scene === 'anim-pendulum') {
    const pivotX = width * 0.5;
    const pivotY = height * 0.1;
    const len = height * 0.66;
    const maxAngle = 0.62;
    const angle = Math.sin(phase * 2) * maxAngle;

    // Guide arc
    ctx.beginPath();
    ctx.arc(pivotX, pivotY, len, Math.PI / 2 - maxAngle, Math.PI / 2 + maxAngle);
    ctx.strokeStyle = `${c0}55`;
    ctx.setLineDash([6, 8]);
    ctx.lineWidth = 2;
    ctx.stroke();
    ctx.setLineDash([]);

    // Spacing trail dots
    for (let i = 1; i <= 10; i++) {
      const tBack = timeSec - i * 0.045;
      const pBack = (tBack / dur) * Math.PI * 2;
      const aBack = Math.sin(pBack * 2) * maxAngle;
      const bx = pivotX + Math.sin(aBack) * len;
      const by = pivotY + Math.cos(aBack) * len;
      ctx.beginPath();
      ctx.arc(bx, by, Math.max(2, 11 - i), 0, Math.PI * 2);
      ctx.fillStyle = c0;
      ctx.globalAlpha = Math.max(0.08, 0.5 - i * 0.045);
      ctx.fill();
    }
    ctx.globalAlpha = 1;

    const bobX = pivotX + Math.sin(angle) * len;
    const bobY = pivotY + Math.cos(angle) * len;
    ctx.beginPath();
    ctx.moveTo(pivotX, pivotY);
    ctx.lineTo(bobX, bobY);
    ctx.strokeStyle = c3;
    ctx.lineWidth = 2.5;
    ctx.stroke();

    const glow = ctx.createRadialGradient(bobX, bobY, 4, bobX, bobY, 48);
    glow.addColorStop(0, c1);
    glow.addColorStop(1, 'rgba(0,0,0,0)');
    ctx.fillStyle = glow;
    ctx.beginPath();
    ctx.arc(bobX, bobY, 48, 0, Math.PI * 2);
    ctx.fill();

    ctx.beginPath();
    ctx.arc(bobX, bobY, 18, 0, Math.PI * 2);
    ctx.fillStyle = c1;
    ctx.fill();
  } else if (scene === 'anim-orbit') {
    const cx = width / 2;
    const cy = height / 2;
    const minDim = Math.min(width, height);
    const rings = [
      { r: minDim * 0.16, speed: 3, size: 8, color: c1 },
      { r: minDim * 0.27, speed: 2, size: 12, color: c2 },
      { r: minDim * 0.39, speed: 1, size: 15, color: c0 },
    ];
    // Corona
    const corona = ctx.createRadialGradient(cx, cy, 8, cx, cy, minDim * 0.2);
    corona.addColorStop(0, c0);
    corona.addColorStop(0.5, `${c1}55`);
    corona.addColorStop(1, 'rgba(0,0,0,0)');
    ctx.fillStyle = corona;
    ctx.beginPath();
    ctx.arc(cx, cy, minDim * 0.2, 0, Math.PI * 2);
    ctx.fill();

    ctx.beginPath();
    ctx.arc(cx, cy, minDim * 0.065, 0, Math.PI * 2);
    ctx.fillStyle = c0;
    ctx.fill();

    for (const ring of rings) {
      ctx.beginPath();
      ctx.arc(cx, cy, ring.r, 0, Math.PI * 2);
      ctx.strokeStyle = 'rgba(255,255,255,0.16)';
      ctx.lineWidth = 1.5;
      ctx.stroke();

      const a = phase * ring.speed - Math.PI / 2;
      const px = cx + Math.cos(a) * ring.r;
      const py = cy + Math.sin(a) * ring.r;
      ctx.beginPath();
      ctx.arc(px, py, ring.size, 0, Math.PI * 2);
      ctx.fillStyle = ring.color;
      ctx.fill();
    }
  } else if (scene === 'anim-kinetic') {
    ctx.fillStyle = c2;
    ctx.fillRect(0, 0, width, height);
    const beat = Math.abs(Math.sin(timeSec * Math.PI * 2));
    const labels = ['SUZAKU ENGINE', 'A–B REPEAT STUDY', 'FRAME STEPPING', 'LOCAL FIRST'];
    const rowH = height / 5.4;
    labels.forEach((label, idx) => {
      const y = height * 0.12 + idx * (rowH + 14);
      const slide = Math.sin(phase * 2 + idx * 0.85) * 44;
      const barW = width * (0.56 + 0.22 * Math.abs(Math.cos(phase + idx)));
      ctx.fillStyle = idx === 0 ? c0 : idx === 2 ? c3 : c1;
      ctx.beginPath();
      ctx.roundRect(width * 0.08 + slide, y, barW, rowH, 10);
      ctx.fill();

      ctx.fillStyle = idx === 0 ? '#ffffff' : c2;
      ctx.font = `800 ${Math.round(rowH * 0.42)}px system-ui, -apple-system, sans-serif`;
      ctx.fillText(label, width * 0.11 + slide, y + rowH * 0.65);
    });
    // Pulse indicator
    ctx.beginPath();
    ctx.arc(width - 42, 42, 10 + beat * 8, 0, Math.PI * 2);
    ctx.fillStyle = c0;
    ctx.fill();
  } else {
    // anim-ripples
    const drops = [
      { x: width * 0.38, y: height * 0.44, offset: 0 },
      { x: width * 0.65, y: height * 0.58, offset: 0.35 },
      { x: width * 0.52, y: height * 0.30, offset: 0.68 },
    ];
    for (const d of drops) {
      for (let ring = 0; ring < 4; ring++) {
        const prog = (timeSec / 3 + d.offset + ring * 0.25) % 1;
        const r = prog * Math.min(width, height) * 0.46;
        ctx.beginPath();
        ctx.arc(d.x, d.y, r, 0, Math.PI * 2);
        ctx.strokeStyle = ring % 2 === 0 ? c0 : c1;
        ctx.lineWidth = Math.max(1, 3.2 * (1 - prog));
        ctx.globalAlpha = Math.max(0, 0.85 * (1 - prog));
        ctx.stroke();
      }
    }
    ctx.globalAlpha = 1;
  }

  // Subtle SMPTE timecode watermark in top-left of canvas so frame stepping is visibly verifiable
  ctx.fillStyle = 'rgba(0,0,0,0.46)';
  ctx.beginPath();
  ctx.roundRect(14, 14, 152, 26, 8);
  ctx.fill();
  ctx.fillStyle = 'rgba(255,255,255,0.88)';
  ctx.font = '600 12px ui-monospace, SFMono-Regular, Menlo, monospace';
  ctx.fillText(`F ${String(frameNum).padStart(3, '0')} · ${timeSec.toFixed(2)}s`, 24, 31);

  ctx.restore();
}
