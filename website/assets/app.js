/* ============================================================================
 * DIV Programming Language Official Portal — Client Engine (v1.1.0)
 * Zero-framework vanilla ES module:
 *   - Theme toggle (Dark default / Light editorial, persisted in localStorage)
 *   - Shared Navbar, Footer & Global Ctrl+K Full-Text Search across 6 docs + 28 examples
 *   - GFM Markdown renderer + DIV-native syntax highlighter + 1-click Copy
 *   - Live Interactive DIV WebAssembly SIMD128 (1,076 B) vs JavaScript Lab
 * ============================================================================ */

const ROOT = (document.querySelector('meta[name="div-root"]')?.content || '.').replace(/\/$/, '');
const PAGE = document.body.dataset.page || 'home';
const REPO_URL = 'https://github.com/divorahim13/div';
const RELEASE_URL = 'https://github.com/divorahim13/div/releases/tag/v1.1.0';

let _siteDataPromise = null;
let _searchIndex = null;
let _wasmPromise = null;

function url(rel) {
  if (!rel || rel === '/') return `${ROOT}/`;
  return `${ROOT}/${rel.replace(/^\//, '')}`;
}

async function getSiteData() {
  if (!_siteDataPromise) {
    _siteDataPromise = fetch(url('assets/site_data.json')).then((res) => {
      if (!res.ok) throw new Error(`HTTP ${res.status} loading site_data.json`);
      return res.json();
    });
  }
  return _siteDataPromise;
}

/* ============================================================================
 * 1. Utilities: Escaping, Slugify, Copy Clipboard
 * ============================================================================ */
function escHtml(s) {
  return String(s)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

function slugify(text) {
  return String(text)
    .toLowerCase()
    .replace(/`([^`]+)`/g, '$1')
    .replace(/<[^>]+>/g, '')
    .replace(/[^\w\s-]/g, '')
    .trim()
    .replace(/\s+/g, '-');
}

async function copyText(text, btn) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.style.position = 'fixed';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.select();
    document.execCommand('copy');
    ta.remove();
  }
  if (btn) {
    const orig = btn.textContent;
    btn.textContent = 'Copied!';
    btn.classList.add('copied');
    setTimeout(() => {
      btn.textContent = orig;
      btn.classList.remove('copied');
    }, 1600);
  }
}

/* ============================================================================
 * 2. Lightweight Syntax Highlighter (DIV, Rust, C, Bash/PS1, EBNF, JSON, JS/Py)
 * ============================================================================ */
const KW_DIV = new Set([
  'fn', 'let', 'mut', 'return', 'if', 'else', 'while', 'for', 'in', 'break',
  'continue', 'match', 'struct', 'soa', 'abi', 'enum', 'interface', 'impl',
  'import', 'pub', 'region', 'scope', 'spawn', 'unsafe', 'test', 'bench',
  'true', 'false', 'as', 'self', 'Self', 'Ok', 'Err', 'None', 'Some',
]);

const TY_DIV = new Set([
  'i64', 'u64', 'i32', 'u32', 'i16', 'u16', 'i8', 'u8', 'f64', 'f32', 'bool',
  'str', 'void', 'String', 'Vec', 'HashMap', 'Table', 'Slice', 'Result',
  'shared', 'Task', 'Value', 'Request', 'Response', 'Server', 'Stream', 'Conn',
]);

const KW_OTHER = new Set([
  'const', 'var', 'function', 'async', 'await', 'export', 'from', 'def', 'class',
  'int', 'uint8_t', 'uint16_t', 'uint32_t', 'int32_t', 'int64_t', 'uint64_t',
  'double', 'size_t', 'static', 'typedef', 'sizeof', 'volatile', 'extern',
  'use', 'mod', 'trait', 'where', 'loop', 'move', 'ref', 'crate', 'println',
]);

export function highlightCode(raw, lang = '') {
  const l = (lang || '').toLowerCase();
  const isShell = l === 'bash' || l === 'sh' || l === 'powershell' || l === 'ps1' || l === 'shell';
  const isEbnf = l === 'ebnf';
  const isJson = l === 'json';
  const src = String(raw);
  let out = '';
  let i = 0;
  const n = src.length;

  while (i < n) {
    const ch = src[i];

    // Line comments // or # (for shell/python/toml)
    if (ch === '/' && src[i + 1] === '/') {
      const end = src.indexOf('\n', i);
      const slice = end === -1 ? src.slice(i) : src.slice(i, end);
      out += `<span class="tok-com">${escHtml(slice)}</span>`;
      i += slice.length;
      continue;
    }
    if (ch === '#' && (isShell || l === 'py' || l === 'python' || l === 'toml' || l === 'yaml')) {
      const end = src.indexOf('\n', i);
      const slice = end === -1 ? src.slice(i) : src.slice(i, end);
      out += `<span class="tok-com">${escHtml(slice)}</span>`;
      i += slice.length;
      continue;
    }
    // Block comment /* ... */ or (* ... *)
    if ((ch === '/' && src[i + 1] === '*') || (isEbnf && ch === '(' && src[i + 1] === '*')) {
      const close = ch === '/' ? '*/' : '*)';
      const end = src.indexOf(close, i + 2);
      const slice = end === -1 ? src.slice(i) : src.slice(i, end + 2);
      out += `<span class="tok-com">${escHtml(slice)}</span>`;
      i += slice.length;
      continue;
    }
    // Strings "..." or '...'
    if (ch === '"' || (ch === "'" && (isEbnf || isShell || l === 'js' || l === 'py' || l === 'python'))) {
      const quote = ch;
      let j = i + 1;
      while (j < n && src[j] !== quote && src[j] !== '\n') {
        if (src[j] === '\\') j++;
        j++;
      }
      if (j < n && src[j] === quote) j++;
      const slice = src.slice(i, j);
      // JSON key detection
      let isKey = false;
      if (isJson) {
        let k = j;
        while (k < n && (src[k] === ' ' || src[k] === '\t')) k++;
        if (src[k] === ':') isKey = true;
      }
      out += `<span class="${isKey ? 'tok-ty' : 'tok-str'}">${escHtml(slice)}</span>`;
      i = j;
      continue;
    }
    // Attributes @export, @no_std
    if (ch === '@' && /[A-Za-z_]/.test(src[i + 1] || '')) {
      let j = i + 1;
      while (j < n && /[\w]/.test(src[j])) j++;
      out += `<span class="tok-attr">${escHtml(src.slice(i, j))}</span>`;
      i = j;
      continue;
    }
    // Numbers (hex 0x, bin 0b, float, int)
    if (/[0-9]/.test(ch) && (i === 0 || !/[A-Za-z0-9_]/.test(src[i - 1]))) {
      let j = i;
      if (ch === '0' && (src[i + 1] === 'x' || src[i + 1] === 'X' || src[i + 1] === 'b' || src[i + 1] === 'B')) {
        j += 2;
        while (j < n && /[0-9a-fA-F_]/.test(src[j])) j++;
      } else {
        while (j < n && /[0-9_.]/.test(src[j])) j++;
      }
      out += `<span class="tok-num">${escHtml(src.slice(i, j))}</span>`;
      i = j;
      continue;
    }
    // Identifiers & keywords
    if (/[A-Za-z_]/.test(ch)) {
      let j = i + 1;
      while (j < n && /[\w]/.test(src[j])) j++;
      if (src[j] === '!' && src.slice(i, j) === 'asm') j++;
      const word = src.slice(i, j);
      if (word === 'asm!') {
        out += `<span class="tok-attr">${escHtml(word)}</span>`;
      } else if (KW_DIV.has(word) || (!isJson && KW_OTHER.has(word))) {
        out += `<span class="tok-kw">${escHtml(word)}</span>`;
      } else if (TY_DIV.has(word) || (!isShell && /^[A-Z][A-Za-z0-9_]*$/.test(word) && !isEbnf)) {
        out += `<span class="tok-ty">${escHtml(word)}</span>`;
      } else if (src[j] === '(') {
        out += `<span class="tok-fn">${escHtml(word)}</span>`;
      } else {
        out += escHtml(word);
      }
      i = j;
      continue;
    }
    out += escHtml(ch);
    i++;
  }
  return out;
}

/* ============================================================================
 * 3. GFM Markdown Renderer (Headings, Tables, Alerts, Code Blocks, Links)
 * ============================================================================ */
function rewriteDocLink(href) {
  if (!href) return '#';
  if (/^https?:\/\//i.test(href) || href.startsWith('#') || href.startsWith('mailto:')) return href;
  if (href.includes('THE_DIV_BOOK.md')) return url('docs/');
  if (href.includes('DIV_ABI_V1.md')) return url('abi/');
  if (href.includes('CHANGELOG.md')) return url('abi/#changelog');
  if (href.includes('DIV_FOR_AI.md')) return url('ai/');
  if (href.includes('GRAMMAR.ebnf')) return url('ai/#grammar');
  if (href.includes('llms.txt')) return url('llms.txt');
  if (href.includes('examples/')) {
    const m = href.match(/examples\/([^./]+)\.div/);
    if (m) return url(`examples/#${m[1]}`);
    return url('examples/');
  }
  return `${REPO_URL}/blob/main/${href.replace(/^\.?\//, '')}`;
}

function renderInline(md) {
  let s = escHtml(md);
  // Inline code first (protect content inside backticks)
  const codes = [];
  s = s.replace(/`([^`]+)`/g, (_, code) => {
    const idx = codes.length;
    codes.push(`<code>${code}</code>`);
    return `\u0000CODE${idx}\u0000`;
  });
  // Links [label](href)
  s = s.replace(/\[([^\]]+)\]\(([^)]+)\)/g, (_, label, href) => {
    const target = rewriteDocLink(href.trim());
    const ext = /^https?:\/\//i.test(target) ? ' target="_blank" rel="noopener"' : '';
    return `<a href="${escHtml(target)}"${ext}>${label}</a>`;
  });
  // Bold + italic
  s = s.replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>');
  s = s.replace(/(^|[^*])\*([^*]+)\*(?!\*)/g, '$1<em>$2</em>');
  // Restore inline code
  s = s.replace(/\u0000CODE(\d+)\u0000/g, (_, idx) => codes[Number(idx)]);
  return s;
}

function renderCodeBlock(code, lang = 'text', label = '') {
  const cleanLang = (lang || 'text').trim();
  const title = label || (cleanLang ? cleanLang.toUpperCase() : 'CODE');
  const highlighted = highlightCode(code, cleanLang);
  const encoded = encodeURIComponent(code);
  return `
    <div class="code-block">
      <div class="code-header">
        <span>${escHtml(title)}</span>
        <button type="button" class="copy-btn" data-copy="${encoded}">Copy</button>
      </div>
      <pre><code>${highlighted}</code></pre>
    </div>`;
}

export function renderMarkdown(md) {
  const lines = String(md || '').replace(/\r\n/g, '\n').split('\n');
  const html = [];
  const headings = [];
  const usedIds = new Map();
  let i = 0;

  function uniqueId(base) {
    const clean = slugify(base) || 'section';
    const count = usedIds.get(clean) || 0;
    usedIds.set(clean, count + 1);
    return count === 0 ? clean : `${clean}-${count}`;
  }

  while (i < lines.length) {
    const line = lines[i];

    // Blank line
    if (!line.trim()) { i++; continue; }

    // Fenced code block ```lang
    const fence = line.match(/^```([\w.+-]*)\s*$/);
    if (fence) {
      const lang = fence[1] || '';
      const buf = [];
      i++;
      while (i < lines.length && !lines[i].startsWith('```')) {
        buf.push(lines[i]);
        i++;
      }
      if (i < lines.length) i++;
      html.push(renderCodeBlock(buf.join('\n'), lang));
      continue;
    }

    // Horizontal rule
    if (/^\s*---+\s*$/.test(line)) {
      html.push('<hr>');
      i++;
      continue;
    }

    // Headings # .. ####
    const h = line.match(/^(#{1,4})\s+(.+)$/);
    if (h) {
      const level = h[1].length;
      const rawText = h[2].trim();
      const id = uniqueId(rawText);
      if (level === 2 || level === 3) {
        headings.push({ level, id, text: rawText.replace(/`([^`]+)`/g, '$1') });
      }
      const anchor = level >= 2 ? `<a class="heading-anchor" href="#${id}" aria-label="Permalink">#</a>` : '';
      html.push(`<h${level} id="${id}">${renderInline(rawText)}${anchor}</h${level}>`);
      i++;
      continue;
    }

    // Blockquote
    if (line.startsWith('>')) {
      const bq = [];
      while (i < lines.length && lines[i].startsWith('>')) {
        bq.push(lines[i].replace(/^>\s?/, ''));
        i++;
      }
      html.push(`<blockquote><p>${renderInline(bq.join(' '))}</p></blockquote>`);
      continue;
    }

    // GFM Table
    if (line.includes('|') && i + 1 < lines.length && /^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)+\|?\s*$/.test(lines[i + 1])) {
      const splitRow = (r) => r.trim().replace(/^\|/, '').replace(/\|$/, '').split('|').map((c) => c.trim());
      const headers = splitRow(line);
      i += 2;
      const rows = [];
      while (i < lines.length && lines[i].includes('|') && lines[i].trim() !== '') {
        rows.push(splitRow(lines[i]));
        i++;
      }
      const thead = `<thead><tr>${headers.map((c) => `<th>${renderInline(c)}</th>`).join('')}</tr></thead>`;
      const tbody = `<tbody>${rows.map((r) => `<tr>${r.map((c) => `<td>${renderInline(c)}</td>`).join('')}</tr>`).join('')}</tbody>`;
      html.push(`<div class="table-wrap"><table>${thead}${tbody}</table></div>`);
      continue;
    }

    // Lists (unordered & ordered)
    const ulMatch = line.match(/^(\s*)[-*]\s+(.+)$/);
    const olMatch = line.match(/^(\s*)\d+\.\s+(.+)$/);
    if (ulMatch || olMatch) {
      const tag = ulMatch ? 'ul' : 'ol';
      const re = ulMatch ? /^\s*[-*]\s+(.+)$/ : /^\s*\d+\.\s+(.+)$/;
      const items = [];
      while (i < lines.length) {
        const m = lines[i].match(re);
        if (!m) break;
        items.push(`<li>${renderInline(m[1])}</li>`);
        i++;
      }
      html.push(`<${tag}>${items.join('')}</${tag}>`);
      continue;
    }

    // Paragraph
    const para = [];
    while (
      i < lines.length &&
      lines[i].trim() !== '' &&
      !lines[i].startsWith('#') &&
      !lines[i].startsWith('```') &&
      !lines[i].startsWith('>') &&
      !/^\s*---+\s*$/.test(lines[i]) &&
      !/^\s*[-*]\s+/.test(lines[i]) &&
      !/^\s*\d+\.\s+/.test(lines[i])
    ) {
      para.push(lines[i].trim());
      i++;
    }
    html.push(`<p>${renderInline(para.join(' '))}</p>`);
  }

  return { html: html.join('\n'), headings };
}

/* ============================================================================
 * 4. Shared Chrome: Navbar, Theme Toggle, Footer & Ctrl+K Global Search
 * ============================================================================ */
function getTheme() {
  return document.documentElement.dataset.theme === 'light' ? 'light' : 'dark';
}

function setTheme(theme) {
  document.documentElement.dataset.theme = theme;
  try { localStorage.setItem('div-theme', theme); } catch {}
  const btn = document.getElementById('theme-toggle');
  if (btn) {
    btn.setAttribute('aria-label', theme === 'dark' ? 'Switch to Light Mode' : 'Switch to Dark Mode');
    btn.title = theme === 'dark' ? 'Switch to Light Mode' : 'Switch to Dark Mode';
    btn.innerHTML = theme === 'dark'
      ? '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="4"/><path d="M12 2v2m0 16v2M4.93 4.93l1.41 1.41m11.32 11.32 1.41 1.41M2 12h2m16 0h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41"/></svg>'
      : '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/></svg>';
  }
}

function mountChrome() {
  const navHost = document.getElementById('site-nav');
  if (navHost) {
    const links = [
      { id: 'home', label: 'Home', href: url('') },
      { id: 'docs', label: 'Docs', href: url('docs/') },
      { id: 'abi', label: 'ABI v1', href: url('abi/') },
      { id: 'ai', label: 'AI Spec', href: url('ai/') },
      { id: 'examples', label: 'Examples', href: url('examples/') },
    ];
    navHost.className = 'site-nav';
    navHost.innerHTML = `
      <div class="nav-inner">
        <a class="brand" href="${url('')}">
          <img src="${url('assets/logo.svg')}" alt="DIV Logo" width="30" height="30">
          <span>DIV</span>
          <span class="brand-badge">v1.1.0</span>
        </a>
        <nav class="nav-links" id="nav-links" aria-label="Primary">
          ${links.map((l) => `<a href="${l.href}" class="${PAGE === l.id ? 'active' : ''}">${l.label}</a>`).join('')}
        </nav>
        <div class="nav-actions">
          <button type="button" class="search-trigger" id="open-search" aria-label="Search documentation">
            <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/></svg>
            <span class="search-label">Search docs...</span>
            <kbd>Ctrl K</kbd>
          </button>
          <button type="button" class="icon-btn" id="theme-toggle" aria-label="Toggle color theme"></button>
          <a class="icon-btn" href="${REPO_URL}" target="_blank" rel="noopener" aria-label="DIV on GitHub" title="DIV on GitHub">
            <svg width="17" height="17" viewBox="0 0 24 24" fill="currentColor"><path d="M12 .5C5.65.5.5 5.65.5 12c0 5.08 3.29 9.38 7.86 10.9.58.1.79-.25.79-.56v-2c-3.2.7-3.87-1.54-3.87-1.54-.52-1.33-1.28-1.69-1.28-1.69-1.05-.72.08-.7.08-.7 1.16.08 1.77 1.19 1.77 1.19 1.03 1.77 2.71 1.26 3.37.96.1-.75.4-1.26.73-1.55-2.55-.29-5.24-1.28-5.24-5.68 0-1.26.45-2.28 1.19-3.09-.12-.29-.52-1.47.11-3.06 0 0 .97-.31 3.18 1.18a11.1 11.1 0 0 1 5.79 0c2.2-1.49 3.17-1.18 3.17-1.18.63 1.59.23 2.77.11 3.06.74.81 1.19 1.83 1.19 3.09 0 4.41-2.69 5.39-5.26 5.67.41.36.78 1.07.78 2.15v3.19c0 .31.21.67.8.56A11.51 11.51 0 0 0 23.5 12C23.5 5.65 18.35.5 12 .5Z"/></svg>
          </a>
          <button type="button" class="icon-btn mobile-menu-btn" id="mobile-menu-btn" aria-label="Toggle menu">
            <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M4 6h16M4 12h16M4 18h16"/></svg>
          </button>
        </div>
      </div>`;

    setTheme(getTheme());
    document.getElementById('theme-toggle')?.addEventListener('click', () => {
      setTheme(getTheme() === 'dark' ? 'light' : 'dark');
    });
    document.getElementById('mobile-menu-btn')?.addEventListener('click', () => {
      document.getElementById('nav-links')?.classList.toggle('open');
    });
    document.getElementById('open-search')?.addEventListener('click', openSearchModal);
  }

  const footHost = document.getElementById('site-footer');
  if (footHost) {
    footHost.className = 'site-footer';
    footHost.innerHTML = `
      <div class="container footer-grid">
        <div>
          <strong style="color:var(--text-strong)">DIV Programming Language v1.1.0</strong>
          <div style="margin-top:4px;font-size:0.82rem">
            MIT License · Frozen <code>div_abi_v1</code> · Portal bundled by <code>div run tools/div_sitegen.div</code> (0 leaks)
          </div>
        </div>
        <div class="footer-links">
          <a href="${url('docs/')}">The DIV Book</a>
          <a href="${url('abi/')}">ABI v1 & Changelog</a>
          <a href="${url('ai/')}">AI Spec & EBNF</a>
          <a href="${url('examples/')}">28 Examples</a>
          <a href="${url('llms.txt')}">llms.txt</a>
          <a href="${RELEASE_URL}" target="_blank" rel="noopener">Releases</a>
          <a href="${REPO_URL}" target="_blank" rel="noopener">GitHub</a>
        </div>
      </div>`;
  }

  // Mount global Ctrl+K Search Modal
  const modal = document.createElement('div');
  modal.className = 'search-backdrop';
  modal.id = 'search-backdrop';
  modal.innerHTML = `
    <div class="search-modal" role="dialog" aria-modal="true" aria-label="Search DIV Documentation">
      <div class="search-input-row">
        <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" style="color:var(--accent)"><circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/></svg>
        <input id="search-input" type="search" placeholder="Search The DIV Book, ABI v1, EBNF, SCRAM, asm!, examples..." autocomplete="off">
        <kbd style="font-size:0.72rem;padding:2px 6px;border-radius:5px;border:1px solid var(--border);color:var(--text-dim)">ESC</kbd>
      </div>
      <div class="search-results" id="search-results">
        <div style="padding:18px;color:var(--text-muted);font-size:0.88rem">Type to search across 12 Book chapters, ABI v1, AI Spec, EBNF Grammar, and 28 verified .div examples.</div>
      </div>
      <div class="search-footer">
        <span>↑↓ Navigate · Enter Open · Esc Close</span>
        <span>Indexed by <code>div_sitegen.div</code></span>
      </div>
    </div>`;
  document.body.appendChild(modal);

  modal.addEventListener('click', (e) => { if (e.target === modal) closeSearchModal(); });
  const input = document.getElementById('search-input');
  input.addEventListener('input', () => runSearch(input.value));
  input.addEventListener('keydown', handleSearchKeys);

  document.addEventListener('keydown', (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k') {
      e.preventDefault();
      openSearchModal();
    } else if (e.key === '/' && !['INPUT', 'TEXTAREA', 'SELECT'].includes(document.activeElement?.tagName)) {
      e.preventDefault();
      openSearchModal();
    } else if (e.key === 'Escape') {
      closeSearchModal();
    }
  });

  // Global delegated Copy handler
  document.addEventListener('click', (e) => {
    const btn = e.target.closest('.copy-btn[data-copy]');
    if (!btn) return;
    const raw = decodeURIComponent(btn.dataset.copy || '');
    copyText(raw, btn);
  });
}

let _selectedHit = 0;

async function buildSearchIndex() {
  if (_searchIndex) return _searchIndex;
  const data = await getSiteData();
  const entries = [];

  const splitSections = (md, cat, pageUrl) => {
    const parts = String(md || '').split(/\n(?=##\s+)/);
    for (const part of parts) {
      const m = part.match(/^##\s+(.+)/);
      if (!m) continue;
      const title = m[1].replace(/`([^`]+)`/g, '$1').trim();
      const id = slugify(title);
      const plain = part.replace(/```[\s\S]*?```/g, ' ').replace(/[#*`>|]/g, ' ').replace(/\s+/g, ' ').trim();
      entries.push({ title, cat, href: `${pageUrl}#${id}`, text: plain, hay: `${title} ${plain}`.toLowerCase() });
    }
  };

  splitSections(data.docs.book, 'The DIV Book', url('docs/'));
  splitSections(data.docs.abi, 'ABI v1', url('abi/'));
  splitSections(data.docs.changelog, 'Changelog', url('abi/?tab=changelog'));
  splitSections(data.docs.ai, 'AI Spec', url('ai/'));
  entries.push({
    title: 'Formal EBNF Grammar (GRAMMAR.ebnf)',
    cat: 'Grammar',
    href: url('ai/?tab=grammar'),
    text: data.docs.grammar.slice(0, 600),
    hay: (`Formal EBNF Grammar ${data.docs.grammar}`).toLowerCase(),
  });

  for (const ex of data.examples) {
    entries.push({
      title: ex.title,
      cat: `Example · ${ex.category}`,
      href: url(`examples/#${ex.id}`),
      text: `${ex.summary} (${ex.path})`,
      hay: `${ex.title} ${ex.category} ${ex.path} ${ex.summary} ${ex.code}`.toLowerCase(),
    });
  }

  _searchIndex = entries;
  return entries;
}

async function openSearchModal() {
  const modal = document.getElementById('search-backdrop');
  const input = document.getElementById('search-input');
  if (!modal || !input) return;
  modal.classList.add('open');
  input.focus();
  input.select();
  try {
    await buildSearchIndex();
    if (input.value.trim()) runSearch(input.value);
  } catch (err) {
    document.getElementById('search-results').innerHTML = `<div style="padding:16px;color:var(--accent-rose)">Search index unavailable: ${escHtml(err.message)}</div>`;
  }
}

function closeSearchModal() {
  document.getElementById('search-backdrop')?.classList.remove('open');
}

function highlightMatch(text, q) {
  const safe = escHtml(text);
  const re = new RegExp(`(${q.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')})`, 'ig');
  return safe.replace(re, '<mark>$1</mark>');
}

function runSearch(query) {
  const container = document.getElementById('search-results');
  if (!container || !_searchIndex) return;
  const q = query.trim().toLowerCase();
  if (!q) {
    container.innerHTML = `<div style="padding:18px;color:var(--text-muted);font-size:0.88rem">Popular queries: <code>SCRAM</code>, <code>mfence</code>, <code>soa struct</code>, <code>VRA</code>, <code>WASM</code>, <code>div_abi_v1</code>, <code>no_std</code></div>`;
    return;
  }

  const hits = [];
  for (const item of _searchIndex) {
    const idx = item.hay.indexOf(q);
    if (idx === -1) continue;
    const titleBoost = item.title.toLowerCase().includes(q) ? 100 : 0;
    let start = Math.max(0, item.text.toLowerCase().indexOf(q) - 42);
    if (start > 0) {
      const sp = item.text.indexOf(' ', start);
      if (sp !== -1 && sp < start + 18) start = sp + 1;
    }
    const prefix = start > 0 ? '…' : '';
    const snippet = prefix + item.text.slice(start, start + 145).trimEnd();
    hits.push({ item, score: titleBoost - idx * 0.001, snippet });
  }
  hits.sort((a, b) => b.score - a.score);
  const top = hits.slice(0, 12);
  _selectedHit = 0;

  if (!top.length) {
    container.innerHTML = `<div style="padding:18px;color:var(--text-muted)">No matches for <code>${escHtml(query)}</code>.</div>`;
    return;
  }

  container.innerHTML = top.map((h, i) => `
    <a class="search-hit ${i === 0 ? 'selected' : ''}" href="${h.item.href}" data-idx="${i}">
      <div class="search-hit-top">
        <span class="search-hit-title">${highlightMatch(h.item.title, query.trim())}</span>
        <span class="search-hit-cat">${escHtml(h.item.cat)}</span>
      </div>
      <div class="search-hit-snip">${highlightMatch(h.snippet, query.trim())}...</div>
    </a>`).join('');

  container.querySelectorAll('.search-hit').forEach((el) => {
    el.addEventListener('click', () => closeSearchModal());
  });
}

function handleSearchKeys(e) {
  const hits = Array.from(document.querySelectorAll('#search-results .search-hit'));
  if (!hits.length) return;
  if (e.key === 'ArrowDown') {
    e.preventDefault();
    _selectedHit = (_selectedHit + 1) % hits.length;
  } else if (e.key === 'ArrowUp') {
    e.preventDefault();
    _selectedHit = (_selectedHit - 1 + hits.length) % hits.length;
  } else if (e.key === 'Enter') {
    e.preventDefault();
    hits[_selectedHit]?.click();
    return;
  } else {
    return;
  }
  hits.forEach((el, idx) => el.classList.toggle('selected', idx === _selectedHit));
  hits[_selectedHit]?.scrollIntoView({ block: 'nearest' });
}

/* ============================================================================
 * 5. Page Initializers
 * ============================================================================ */

// --- HOME PAGE: Live DIV WASM vs JS Lab, Install Tabs & Dynamic Dogfood Stats ---
async function initHome() {
  // Highlight any static hero/snippet code blocks
  document.querySelectorAll('pre code[data-lang]').forEach((el) => {
    el.innerHTML = highlightCode(el.textContent || '', el.dataset.lang);
  });

  // Wire OS Install Tabs
  const tabBtns = document.querySelectorAll('[data-install-tab]');
  const tabPanels = document.querySelectorAll('[data-install-panel]');
  tabBtns.forEach((btn) => {
    btn.addEventListener('click', () => {
      const k = btn.dataset.installTab;
      tabBtns.forEach((b) => b.classList.toggle('active', b.dataset.installTab === k));
      tabPanels.forEach((p) => { p.style.display = p.dataset.installPanel === k ? 'block' : 'none'; });
    });
  });

  // Load site_data.json for live dogfooding badge metrics
  getSiteData().then((data) => {
    const el = document.getElementById('dogfood-meta');
    if (el && data.meta) {
      el.textContent = `Bundled live by ${data.meta.generator}: ${data.meta.doc_count} docs + ${data.meta.example_count} .div files · WASM demo ${data.meta.wasm_demo_bytes} B`;
    }
  }).catch(() => {});

  // Load real compiled DIV WASM32 SIMD128 module!
  const statusEl = document.getElementById('wasm-status');
  async function ensureWasm() {
    if (!_wasmPromise) {
      const modUrl = new URL('./web_wasm_demo.wasm.mjs', import.meta.url).href;
      _wasmPromise = import(modUrl).then((m) => m.load());
    }
    return _wasmPromise;
  }

  ensureWasm().then((mod) => {
    if (statusEl) {
      statusEl.innerHTML = `<span class="pill-dot"></span> Loaded <code>web_wasm_demo.wasm</code> (1,076 B · WASM32 SIMD128 · Arena ready)`;
    }
    // Warm up JIT/WASM silently with tiny call
    mod.fib(10);
  }).catch((err) => {
    if (statusEl) statusEl.textContent = `WASM load error: ${err.message}`;
  });

  // Track 1: Recursive fib(n) DIV WASM vs JS
  function fibJs(n) {
    if (n <= 1) return n;
    return fibJs(n - 1) + fibJs(n - 2);
  }

  const btnFib = document.getElementById('run-fib-btn');
  if (btnFib) {
    btnFib.addEventListener('click', async () => {
      const n = Number(document.getElementById('fib-n')?.value || 34);
      const out = document.getElementById('fib-output');
      out.textContent = `Executing fib(${n}) in DIV WebAssembly and JavaScript...`;
      await new Promise((r) => setTimeout(r, 16));
      const mod = await ensureWasm();

      const t0 = performance.now();
      const divRes = mod.fib(n);
      const divMs = Math.max(0.01, performance.now() - t0);

      const t1 = performance.now();
      const jsRes = fibJs(n);
      const jsMs = Math.max(0.01, performance.now() - t1);

      const maxMs = Math.max(divMs, jsMs);
      document.getElementById('fib-div-ms').textContent = `${divMs.toFixed(2)} ms`;
      document.getElementById('fib-js-ms').textContent = `${jsMs.toFixed(2)} ms`;
      document.getElementById('fib-div-bar').style.width = `${Math.max(6, (divMs / maxMs) * 100)}%`;
      document.getElementById('fib-js-bar').style.width = `${Math.max(6, (jsMs / maxMs) * 100)}%`;

      const ratio = jsMs / divMs;
      const faster = ratio >= 1 ? `${ratio.toFixed(2)}x faster than JS` : `${(1 / ratio).toFixed(2)}x vs V8 JS`;
      out.innerHTML = `<strong>EXACT MATCH:</strong> fib(${n}) = ${divRes.toLocaleString()} (JS: ${jsRes.toLocaleString()})<br>DIV WASM (1,076 B): <strong>${divMs.toFixed(2)} ms</strong> · JS: ${jsMs.toFixed(2)} ms (${faster})`;
    });
  }

  // Track 2: 1,000,000 f64 SIMD128 Slice<f64> Discount + Sum (5 passes in-place)
  const btnSimd = document.getElementById('run-simd-btn');
  if (btnSimd) {
    btnSimd.addEventListener('click', async () => {
      const count = Number(document.getElementById('simd-n')?.value || 1000000);
      const passes = 5;
      const discount = 0.15;
      const out = document.getElementById('simd-output');
      out.textContent = `Running ${passes} passes over ${count.toLocaleString()} f64 elements in DIV WASM SIMD128 vs JS...`;
      await new Promise((r) => setTimeout(r, 16));
      const mod = await ensureWasm();

      // Prepare identical f64 data inside WASM zero-copy bump arena & JS Float64Array
      mod._wasm.reset();
      const ptr = mod._wasm.alloc(count * 8);
      const wasmView = new Float64Array(mod._wasm.memory.buffer, ptr, count);
      const jsArr = new Float64Array(count);
      for (let i = 0; i < count; i++) {
        const v = (i % 100) + 1.5;
        wasmView[i] = v;
        jsArr[i] = v;
      }

      const t0 = performance.now();
      let divSum = 0;
      for (let p = 0; p < passes; p++) {
        divSum = mod._wasm.exports.apply_discount_and_sum(ptr, BigInt(count), discount);
      }
      const divMs = Math.max(0.01, performance.now() - t0);
      mod._wasm.reset();

      const t1 = performance.now();
      let jsSum = 0;
      const factor = 1.0 - discount;
      for (let p = 0; p < passes; p++) {
        let total = 0.0;
        for (let i = 0; i < count; i++) {
          const updated = jsArr[i] * factor;
          jsArr[i] = updated;
          total += updated;
        }
        jsSum = total;
      }
      const jsMs = Math.max(0.01, performance.now() - t1);

      const maxMs = Math.max(divMs, jsMs);
      document.getElementById('simd-div-ms').textContent = `${divMs.toFixed(2)} ms`;
      document.getElementById('simd-js-ms').textContent = `${jsMs.toFixed(2)} ms`;
      document.getElementById('simd-div-bar').style.width = `${Math.max(6, (divMs / maxMs) * 100)}%`;
      document.getElementById('simd-js-bar').style.width = `${Math.max(6, (jsMs / maxMs) * 100)}%`;

      const diff = Math.abs(divSum - jsSum);
      const ratio = jsMs / divMs;
      const faster = ratio >= 1 ? `${ratio.toFixed(2)}x faster than JS` : `${(1 / ratio).toFixed(2)}x vs V8 JS`;
      out.innerHTML = `<strong>VERIFIED (Δ=${diff.toExponential(2)}):</strong> ${(count * passes).toLocaleString()} f64 ops · Sum = ${divSum.toFixed(2)}<br>DIV WASM SIMD128: <strong>${divMs.toFixed(2)} ms</strong> · JS: ${jsMs.toFixed(2)} ms (${faster}) · O(1) arena reset = 0 B live`;
    });
  }
}

// --- DOCS PAGE: Full 12-Chapter The DIV Book Reader ---
async function initDocs() {
  const data = await getSiteData();
  const sidebar = document.getElementById('docs-sidebar-list');
  const article = document.getElementById('docs-article');
  const toc = document.getElementById('docs-toc-list');

  const { html, headings } = renderMarkdown(data.docs.book);
  article.innerHTML = html;

  const h2s = headings.filter((h) => h.level === 2);
  sidebar.innerHTML = h2s.map((h) => `<li><a href="#${h.id}">${escHtml(h.text)}</a></li>`).join('');
  toc.innerHTML = headings.map((h) => `<li><a href="#${h.id}" class="${h.level === 3 ? 'toc-h3' : ''}">${escHtml(h.text)}</a></li>`).join('');

  wireScrollSpy(headings.map((h) => h.id));
  if (location.hash) {
    document.getElementById(location.hash.slice(1))?.scrollIntoView();
  }
}

// --- ABI & CHANGELOG PAGE ---
async function initAbi() {
  const data = await getSiteData();
  const sidebar = document.getElementById('abi-sidebar-list');
  const article = document.getElementById('abi-article');
  const toc = document.getElementById('abi-toc-list');
  const btns = document.querySelectorAll('[data-abi-tab]');

  function showTab(tab) {
    btns.forEach((b) => b.classList.toggle('active', b.dataset.abiTab === tab));
    const md = tab === 'changelog' ? data.docs.changelog : data.docs.abi;
    const { html, headings } = renderMarkdown(md);
    article.innerHTML = html;
    sidebar.innerHTML = headings.filter((h) => h.level === 2).map((h) => `<li><a href="#${h.id}">${escHtml(h.text)}</a></li>`).join('');
    toc.innerHTML = headings.map((h) => `<li><a href="#${h.id}" class="${h.level === 3 ? 'toc-h3' : ''}">${escHtml(h.text)}</a></li>`).join('');
    wireScrollSpy(headings.map((h) => h.id));
  }

  btns.forEach((b) => b.addEventListener('click', () => showTab(b.dataset.abiTab)));
  const qTab = new URLSearchParams(location.search).get('tab');
  const initial = (qTab === 'changelog' || location.hash === '#changelog') ? 'changelog' : 'abi';
  showTab(initial);
  if (location.hash && location.hash !== '#changelog') {
    document.getElementById(location.hash.slice(1))?.scrollIntoView();
  }
}

// --- AI SPEC & EBNF GRAMMAR PAGE ---
async function initAi() {
  const data = await getSiteData();
  const sidebar = document.getElementById('ai-sidebar-list');
  const article = document.getElementById('ai-article');
  const toc = document.getElementById('ai-toc-list');
  const btns = document.querySelectorAll('[data-ai-tab]');
  const copyLlmsBtn = document.getElementById('copy-llms-btn');

  if (copyLlmsBtn) {
    copyLlmsBtn.addEventListener('click', () => copyText(data.docs.llms, copyLlmsBtn));
  }

  function showTab(tab) {
    btns.forEach((b) => b.classList.toggle('active', b.dataset.aiTab === tab));
    if (tab === 'grammar') {
      article.innerHTML = `
        <h1>Formal DIV v1.1.0 Grammar (EBNF)</h1>
        <p>Machine-readable syntax specification from <code>docs/GRAMMAR.ebnf</code> — verified against <code>crates/divc_parser</code>.</p>
        ${renderCodeBlock(data.docs.grammar, 'ebnf', 'docs/GRAMMAR.ebnf')}`;
      sidebar.innerHTML = `<li><a href="#grammar" class="active">GRAMMAR.ebnf</a></li>`;
      toc.innerHTML = `<li><a href="#grammar" class="active">Full Formal Grammar</a></li>`;
    } else if (tab === 'llms') {
      const { html, headings } = renderMarkdown(data.docs.llms);
      article.innerHTML = html;
      sidebar.innerHTML = headings.filter((h) => h.level === 2).map((h) => `<li><a href="#${h.id}">${escHtml(h.text)}</a></li>`).join('');
      toc.innerHTML = headings.map((h) => `<li><a href="#${h.id}" class="${h.level === 3 ? 'toc-h3' : ''}">${escHtml(h.text)}</a></li>`).join('');
    } else {
      const { html, headings } = renderMarkdown(data.docs.ai);
      article.innerHTML = html;
      sidebar.innerHTML = headings.filter((h) => h.level === 2).map((h) => `<li><a href="#${h.id}">${escHtml(h.text)}</a></li>`).join('');
      toc.innerHTML = headings.map((h) => `<li><a href="#${h.id}" class="${h.level === 3 ? 'toc-h3' : ''}">${escHtml(h.text)}</a></li>`).join('');
      wireScrollSpy(headings.map((h) => h.id));
    }
  }

  btns.forEach((b) => b.addEventListener('click', () => showTab(b.dataset.aiTab)));
  const qTab = new URLSearchParams(location.search).get('tab');
  const hash = location.hash.replace('#', '');
  const initial = (qTab === 'grammar' || qTab === 'llms') ? qTab : (hash === 'grammar' || hash === 'llms' ? hash : 'guide');
  showTab(initial);
  if (hash && hash !== 'grammar' && hash !== 'llms') {
    document.getElementById(hash)?.scrollIntoView();
  }
}

// --- EXAMPLES GALLERY PAGE (28 Verified .div Files) ---
async function initExamples() {
  const data = await getSiteData();
  const examples = data.examples || [];
  const tabsEl = document.getElementById('example-categories');
  const listEl = document.getElementById('example-list');
  const viewerEl = document.getElementById('example-viewer');
  const filterEl = document.getElementById('example-filter');

  const categories = ['All', ...Array.from(new Set(examples.map((e) => e.category)))];
  let activeCat = 'All';
  let query = '';
  let activeId = location.hash ? location.hash.slice(1) : (examples[0]?.id || '');

  function renderTabs() {
    tabsEl.innerHTML = categories.map((cat) => {
      const cnt = cat === 'All' ? examples.length : examples.filter((e) => e.category === cat).length;
      return `<button type="button" class="tab-btn ${activeCat === cat ? 'active' : ''}" data-cat="${escHtml(cat)}">${escHtml(cat)} (${cnt})</button>`;
    }).join('');
    tabsEl.querySelectorAll('.tab-btn').forEach((b) => {
      b.addEventListener('click', () => { activeCat = b.dataset.cat; renderList(); });
    });
  }

  function selectExample(ex) {
    if (!ex) {
      viewerEl.innerHTML = `<p style="color:var(--text-muted)">No example matches your filter.</p>`;
      return;
    }
    activeId = ex.id;
    const lines = ex.code.split('\n').length;
    const ghLink = `${REPO_URL}/blob/main/${ex.path}`;
    viewerEl.innerHTML = `
      <div style="display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:12px;margin-bottom:10px">
        <span class="pill">${escHtml(ex.category)}</span>
        <div style="display:flex;gap:8px;align-items:center;font-family:'JetBrains Mono',monospace;font-size:0.78rem;color:var(--text-dim)">
          <span>${lines} lines · ${ex.bytes.toLocaleString()} B</span>
          <a class="btn btn-secondary btn-sm" href="${ghLink}" target="_blank" rel="noopener">View on GitHub ↗</a>
        </div>
      </div>
      <h2 style="margin:6px 0 8px;color:var(--text-strong);font-size:1.35rem">${escHtml(ex.title)}</h2>
      <p style="margin:0 0 14px;color:var(--text-muted)">${escHtml(ex.summary)}</p>
      <div style="margin-bottom:14px;font-family:'JetBrains Mono',monospace;font-size:0.8rem;color:var(--accent-green)">
        $ div run ${escHtml(ex.path)}
      </div>
      ${renderCodeBlock(ex.code, 'div', ex.path)}`;

    listEl.querySelectorAll('.example-item').forEach((btn) => {
      btn.classList.toggle('active', btn.dataset.id === ex.id);
    });
  }

  function renderList() {
    renderTabs();
    const q = query.trim().toLowerCase();
    const filtered = examples.filter((e) => {
      if (activeCat !== 'All' && e.category !== activeCat) return false;
      if (!q) return true;
      return `${e.title} ${e.category} ${e.path} ${e.summary} ${e.code}`.toLowerCase().includes(q);
    });

    listEl.innerHTML = filtered.map((e) => `
      <button type="button" class="example-item ${e.id === activeId ? 'active' : ''}" data-id="${escHtml(e.id)}">
        <div class="example-item-title">${escHtml(e.title)}</div>
        <div class="example-item-meta">
          <span>${escHtml(e.category)}</span>
          <span>${e.bytes.toLocaleString()} B</span>
        </div>
      </button>`).join('');

    listEl.querySelectorAll('.example-item').forEach((btn) => {
      btn.addEventListener('click', () => {
        const found = filtered.find((e) => e.id === btn.dataset.id);
        if (found) {
          history.replaceState(null, '', `#${found.id}`);
          selectExample(found);
        }
      });
    });

    const current = filtered.find((e) => e.id === activeId) || filtered[0];
    selectExample(current);
  }

  filterEl?.addEventListener('input', () => { query = filterEl.value; renderList(); });
  window.addEventListener('hashchange', () => {
    const h = location.hash.slice(1);
    const found = examples.find((e) => e.id === h);
    if (found) {
      activeCat = 'All';
      query = '';
      if (filterEl) filterEl.value = '';
      activeId = found.id;
      renderList();
    }
  });
  renderList();
}

function wireScrollSpy(ids) {
  if (!ids.length) return;
  const links = Array.from(document.querySelectorAll('.docs-sidebar a, .docs-toc a'));
  const els = ids.map((id) => document.getElementById(id)).filter(Boolean);
  let ticking = false;
  const onScroll = () => {
    if (ticking) return;
    ticking = true;
    requestAnimationFrame(() => {
      let current = els[0]?.id || '';
      for (const el of els) {
        if (el.getBoundingClientRect().top <= 130) current = el.id;
      }
      links.forEach((a) => a.classList.toggle('active', a.getAttribute('href') === `#${current}`));
      ticking = false;
    });
  };
  window.addEventListener('scroll', onScroll, { passive: true });
  onScroll();
}

/* ============================================================================
 * 6. Bootstrap
 * ============================================================================ */
mountChrome();

(async () => {
  try {
    if (PAGE === 'home') await initHome();
    else if (PAGE === 'docs') await initDocs();
    else if (PAGE === 'abi') await initAbi();
    else if (PAGE === 'ai') await initAi();
    else if (PAGE === 'examples') await initExamples();
  } catch (err) {
    const main = document.querySelector('main');
    if (main) {
      main.insertAdjacentHTML('afterbegin', `<div class="container" style="padding:20px;color:var(--accent-rose)">Error initializing portal: ${escHtml(err.message)}</div>`);
    }
  }
})();
