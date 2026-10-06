/*
 * DICOM Gateway archive browser.
 *
 * Searches the archive over QIDO-RS and shows the result as a tree:
 * patient → study → series → instance. Patients and studies come from the
 * search itself; series and instances are queried when their parent is first
 * expanded. Everything is rendered through textContent — no value from the
 * archive is ever interpreted as markup.
 */
'use strict';

(() => {
  const BASE = '/dicomweb';
  /** Matches one study search returns; the server caps it again. */
  const STUDY_LIMIT = 500;
  /** Series or instances fetched per page; a bigger series offers "load more". */
  const CHILD_LIMIT = 1000;

  // ── DICOM JSON ────────────────────────────────────────────────────────────

  /** Keywords of the attributes the archive returns. */
  const KEYWORDS = {
    '00080005': 'SpecificCharacterSet',
    '00080016': 'SOPClassUID',
    '00080018': 'SOPInstanceUID',
    '00080020': 'StudyDate',
    '00080021': 'SeriesDate',
    '00080030': 'StudyTime',
    '00080031': 'SeriesTime',
    '00080050': 'AccessionNumber',
    '00080052': 'QueryRetrieveLevel',
    '00080056': 'InstanceAvailability',
    '00080060': 'Modality',
    '00080061': 'ModalitiesInStudy',
    '00080090': 'ReferringPhysicianName',
    '00081030': 'StudyDescription',
    '0008103E': 'SeriesDescription',
    '00081190': 'RetrieveURL',
    '00100010': 'PatientName',
    '00100020': 'PatientID',
    '00100030': 'PatientBirthDate',
    '00100040': 'PatientSex',
    '00101010': 'PatientAge',
    '0020000D': 'StudyInstanceUID',
    '0020000E': 'SeriesInstanceUID',
    '00200010': 'StudyID',
    '00200011': 'SeriesNumber',
    '00200013': 'InstanceNumber',
    '00201206': 'NumberOfStudyRelatedSeries',
    '00201208': 'NumberOfStudyRelatedInstances',
    '00201209': 'NumberOfSeriesRelatedInstances',
    '00280010': 'Rows',
    '00280011': 'Columns',
    '00280100': 'BitsAllocated',
    '00400244': 'PerformedProcedureStepStartDate',
  };
  const TAG = Object.fromEntries(Object.entries(KEYWORDS).map(([tag, kw]) => [kw, tag]));
  const PATIENT_TAGS = ['PatientName', 'PatientID', 'PatientBirthDate', 'PatientSex'].map((k) => TAG[k]);

  /** Every value of an attribute, as strings. Person names in Alphabetic form. */
  function values(obj, tag) {
    const element = obj && (obj[tag] || obj[tag.toLowerCase()]);
    if (!element || !Array.isArray(element.Value)) return [];
    return element.Value.map((v) => {
      if (v === null || v === undefined) return '';
      if (typeof v === 'object') return v.Alphabetic ?? JSON.stringify(v);
      return String(v);
    });
  }

  function first(obj, tag) {
    return values(obj, tag)[0] ?? '';
  }

  /** `DOE^JANE^^DR` → `DOE, JANE DR`. */
  function personName(value) {
    const [family = '', given = '', middle = '', prefix = '', suffix = ''] = value.split('^');
    const rest = [prefix, given, middle, suffix].filter(Boolean).join(' ');
    return [family, rest].filter(Boolean).join(', ') || '(no name)';
  }

  function date(value) {
    return /^\d{8}$/.test(value) ? `${value.slice(0, 4)}-${value.slice(4, 6)}-${value.slice(6)}` : value;
  }

  /** Numeric sort key; a missing or non-numeric value sorts last. */
  function number(value) {
    const n = Number.parseFloat(value);
    return Number.isFinite(n) ? n : Number.POSITIVE_INFINITY;
  }

  function plural(n, one, many = `${one}s`) {
    return `${n} ${n === 1 ? one : many}`;
  }

  /** A byte count as a file manager shows it: decimal units, three digits. */
  function bytes(n) {
    if (n < 1000) return `${n} B`;
    const units = ['kB', 'MB', 'GB', 'TB'];
    let v = n;
    let i = -1;
    do { v /= 1000; i += 1; } while (v >= 1000 && i < units.length - 1);
    return `${v.toFixed(v < 10 ? 1 : 0)} ${units[i]}`;
  }

  // ── DOM ───────────────────────────────────────────────────────────────────

  /** Build an element. Children are nodes or strings; strings become text. */
  function el(name, attrs = {}, ...children) {
    const node = document.createElement(name);
    for (const [key, value] of Object.entries(attrs)) {
      if (value === undefined || value === null || value === false) continue;
      if (key === 'class') node.className = value;
      else if (key === 'text') node.textContent = value;
      else node.setAttribute(key, value === true ? '' : value);
    }
    for (const child of children.flat()) {
      if (child === null || child === undefined || child === false) continue;
      node.append(child instanceof Node ? child : document.createTextNode(String(child)));
    }
    return node;
  }

  const tree = document.getElementById('tree');
  const treeEmpty = document.getElementById('tree-empty');
  const detail = document.getElementById('detail');
  const status = document.getElementById('status');
  const form = document.getElementById('search-form');
  const input = document.getElementById('term');

  // The query details start folded away; the menu button opens them beside
  // the tree (below it on a narrow window).
  const layout = document.getElementById('layout');
  const detailsToggle = document.getElementById('details-toggle');
  detailsToggle.addEventListener('click', () => {
    const open = detailsToggle.getAttribute('aria-expanded') !== 'true';
    detailsToggle.setAttribute('aria-expanded', String(open));
    detail.hidden = !open;
    layout.classList.toggle('details-open', open);
  });

  function setStatus(...parts) {
    status.replaceChildren(...parts);
  }

  // ── QIDO-RS ───────────────────────────────────────────────────────────────

  /**
   * One QIDO-RS request, as the detail pane shows it: the path, the keys the
   * path carries, and the query parameters.
   */
  function request(path, pathKeys, params) {
    return { path, pathKeys, params };
  }

  function requestUrl(req, extra = {}) {
    const params = new URLSearchParams({ ...req.params, ...extra });
    const query = params.toString();
    return query ? `${req.path}?${query}` : req.path;
  }

  async function qido(req, extra = {}) {
    const res = await fetch(requestUrl(req, extra), {
      headers: { Accept: 'application/dicom+json' },
    });
    if (!res.ok) {
      const body = (await res.text()).trim().slice(0, 300);
      throw new Error(`${res.status} ${res.statusText}${body ? ` — ${body}` : ''}`);
    }
    const items = await res.json();
    return {
      items: Array.isArray(items) ? items : [],
      // PS3.18 §8.3.4.4: the server says so when `limit` cut the matches.
      truncated: res.headers.has('Warning'),
    };
  }

  const sopClassNames = new Map();

  /** Standard name of a SOP class, looked up once per UID. */
  function sopClassName(uid) {
    if (!uid) return Promise.resolve('');
    if (!sopClassNames.has(uid)) {
      sopClassNames.set(
        uid,
        fetch(`/api/sop-class?uid=${encodeURIComponent(uid)}`)
          .then((res) => (res.ok ? res.json() : { name: '' }))
          .then((answer) => answer.name || '')
          .catch(() => ''),
      );
    }
    return sopClassNames.get(uid);
  }

  // ── Model ─────────────────────────────────────────────────────────────────
  //
  // A node is a plain object:
  //   kind       'patient' | 'study' | 'series' | 'instance'
  //   depth      0..3
  //   parent     node or null
  //   data       the DICOM JSON object (for a patient: its patient attributes)
  //   requests   the QIDO-RS requests that produced this node
  //   children   null until loaded, then an array of nodes
  //   state      'idle' | 'loading' | 'loaded' | 'error' | 'stale'
  //   expanded   whether its children are shown
  //   more       for a loaded study/series: whether the server has more children
  //   li         its tree item

  /** Search generation: a response for an older search is dropped. */
  let generation = 0;
  let searchRequests = [];
  let selected = null;
  const nodeOf = new WeakMap();

  function expandable(node) {
    return node.kind !== 'instance' && node.state !== 'stale';
  }

  /** The request listing this node's children. */
  function childRequest(node) {
    const study = first(node.kind === 'study' ? node.data : node.parent.data, TAG.StudyInstanceUID);
    if (node.kind === 'study') {
      return request(
        `${BASE}/studies/${encodeURIComponent(study)}/series`,
        { StudyInstanceUID: study },
        {},
      );
    }
    const series = first(node.data, TAG.SeriesInstanceUID);
    return request(
      `${BASE}/studies/${encodeURIComponent(study)}/series/${encodeURIComponent(series)}/instances`,
      { StudyInstanceUID: study, SeriesInstanceUID: series },
      {},
    );
  }

  function makeNode(kind, parent, data, requests) {
    return {
      kind,
      depth: parent ? parent.depth + 1 : 0,
      parent,
      data,
      requests,
      children: null,
      state: 'idle',
      expanded: false,
      more: false,
      li: null,
    };
  }

  function sortChildren(node) {
    const key = {
      series: (n) => number(first(n.data, TAG.SeriesNumber)),
      instance: (n) => number(first(n.data, TAG.InstanceNumber)),
    };
    const k = node.children[0] && key[node.children[0].kind];
    if (k) node.children.sort((a, b) => k(a) - k(b));
  }

  // ── Search ────────────────────────────────────────────────────────────────

  async function runSearch(term) {
    const gen = ++generation;
    selected = null;
    tree.replaceChildren();
    treeEmpty.hidden = true;
    renderDetail();
    updateSendBar();

    // QIDO-RS has no escaping: a term that already holds a wildcard is taken as
    // the pattern the operator meant. Anything else is a substring search.
    const pattern = /[*?]/.test(term) ? term : `*${term}*`;
    searchRequests = [
      request(`${BASE}/studies`, {}, { PatientName: pattern, limit: String(STUDY_LIMIT) }),
      request(`${BASE}/studies`, {}, { PatientID: pattern, limit: String(STUDY_LIMIT) }),
    ];

    setStatus(el('span', { class: 'spinner' }), ' Searching…');

    let results;
    try {
      // "Name or ID" is two searches: QIDO-RS matches all keys, never any.
      results = await Promise.all(searchRequests.map((req) => qido(req)));
    } catch (e) {
      if (gen !== generation) return;
      setStatus(el('span', { class: 'error', text: `Search failed: ${e.message}` }));
      treeEmpty.hidden = false;
      treeEmpty.textContent = 'No results.';
      return;
    }
    if (gen !== generation) return;

    // Merge on StudyInstanceUID, remembering which request found each study.
    const studies = new Map();
    results.forEach((result, i) => {
      for (const obj of result.items) {
        const uid = first(obj, TAG.StudyInstanceUID);
        if (!uid) continue;
        if (!studies.has(uid)) studies.set(uid, { data: obj, requests: [] });
        studies.get(uid).requests.push(searchRequests[i]);
      }
    });

    const patients = groupPatients([...studies.values()]);
    for (const patient of patients) tree.append(renderNode(patient));
    loadSizes(patients.flatMap((p) => p.children));

    const truncated = results.some((r) => r.truncated);
    const summary = `${plural(studies.size, 'study', 'studies')} · ${plural(patients.length, 'patient')}`;
    setStatus(
      summary,
      truncated
        ? el('span', {
            class: 'warn',
            text: ` — only the first ${STUDY_LIMIT} matches of each search are shown; narrow the search.`,
          })
        : '',
    );

    if (patients.length === 0) {
      treeEmpty.hidden = false;
      treeEmpty.textContent = `Nothing in the archive matches “${term}” by name or ID.`;
      return;
    }
    focusNode(patients[0], false);
  }

  /**
   * Group studies into patients by PatientID, or by name where a study has no
   * ID. One ID under several names is kept as one patient and flagged — a
   * data-quality finding the tree should not hide.
   */
  function groupPatients(studies) {
    const byKey = new Map();
    for (const study of studies) {
      const id = first(study.data, TAG.PatientID);
      const name = first(study.data, TAG.PatientName);
      const key = id ? `id:${id}` : `name:${name}`;
      if (!byKey.has(key)) {
        const data = {};
        for (const tag of PATIENT_TAGS) if (study.data[tag]) data[tag] = study.data[tag];
        const patient = makeNode('patient', null, data, searchRequests);
        patient.names = new Set();
        patient.children = [];
        patient.state = 'loaded';
        byKey.set(key, patient);
      }
      const patient = byKey.get(key);
      patient.names.add(name);
      patient.children.push(makeNode('study', patient, study.data, study.requests));
    }

    const patients = [...byKey.values()];
    for (const patient of patients) {
      patient.children.sort((a, b) =>
        first(b.data, TAG.StudyDate).localeCompare(first(a.data, TAG.StudyDate)));
    }
    patients.sort((a, b) =>
      personName(first(a.data, TAG.PatientName)).localeCompare(personName(first(b.data, TAG.PatientName)))
      || first(a.data, TAG.PatientID).localeCompare(first(b.data, TAG.PatientID)));
    return patients;
  }

  // ── Tree rendering ────────────────────────────────────────────────────────

  function cells(node) {
    const d = node.data;
    switch (node.kind) {
      case 'patient': {
        const id = first(d, TAG.PatientID);
        const names = [...node.names];
        return [
          el('span', { class: 'cell main', text: personName(first(d, TAG.PatientName)) }),
          el('span', { class: 'cell mono muted', text: id ? `ID ${id}` : 'no ID' }),
          names.length > 1
            ? el('span', {
                class: 'badge',
                title: `This ID carries ${names.length} names:\n${names.map(personName).join('\n')}`,
                text: `${names.length} names`,
              })
            : null,
          el('span', { class: 'cell count', text: plural(node.children.length, 'study', 'studies') }),
          sizeCell(node),
        ];
      }
      case 'study': {
        const series = first(d, TAG.NumberOfStudyRelatedSeries);
        const instances = first(d, TAG.NumberOfStudyRelatedInstances);
        const count = [series && plural(+series, 'series', 'series'), instances && `${instances} inst`]
          .filter(Boolean).join(' · ');
        return [
          el('span', { class: 'cell mono', text: date(first(d, TAG.StudyDate)) || 'no date' }),
          el('span', { class: 'cell muted', text: values(d, TAG.ModalitiesInStudy).join(', ') }),
          el('span', { class: 'cell grow', text: first(d, TAG.StudyDescription) || '(no description)' }),
          count ? el('span', { class: 'cell count', text: count }) : null,
          sizeCell(node),
        ];
      }
      case 'series': {
        const instances = first(d, TAG.NumberOfSeriesRelatedInstances);
        return [
          el('span', { class: 'cell mono', text: `#${first(d, TAG.SeriesNumber) || '?'}` }),
          el('span', { class: 'cell muted', text: first(d, TAG.Modality) }),
          el('span', { class: 'cell grow', text: first(d, TAG.SeriesDescription) || '(no description)' }),
          instances ? el('span', { class: 'cell count', text: `${instances} inst` }) : null,
          sizeCell(node),
        ];
      }
      default: {
        const name = el('span', { class: 'cell', text: '' });
        sopClassName(first(d, TAG.SOPClassUID)).then((n) => {
          name.textContent = n || first(d, TAG.SOPClassUID);
        });
        return [
          el('span', { class: 'cell mono', text: `#${first(d, TAG.InstanceNumber) || '?'}` }),
          name,
          el('span', { class: 'cell grow mono muted', text: first(d, TAG.SOPInstanceUID) }),
          sizeCell(node),
        ];
      }
    }
  }

  // ── Sizes on disk ─────────────────────────────────────────────────────────

  const UID_TAG = { study: TAG.StudyInstanceUID, series: TAG.SeriesInstanceUID, instance: TAG.SOPInstanceUID };

  /** Bytes on disk, or undefined while unknown. A patient is its studies. */
  function sizeOf(node) {
    if (node.kind !== 'patient') return node.size;
    let total = 0;
    for (const child of node.children) {
      if (child.size === undefined) return undefined;
      total += child.size;
    }
    return total;
  }

  function sizeCell(node) {
    const size = sizeOf(node);
    return el('span', {
      class: 'cell size',
      title: size === undefined ? null : `${size.toLocaleString()} bytes on disk`,
      text: size === undefined ? '' : bytes(size),
    });
  }

  function refreshSize(node) {
    const cell = node.li && node.li.querySelector(':scope > .row > .size');
    if (cell) cell.replaceWith(sizeCell(node));
  }

  /**
   * Ask the gateway for the bytes on disk of these nodes, all of one level,
   * and show them. Best-effort: a failure leaves the sizes blank.
   */
  async function loadSizes(nodes) {
    if (nodes.length === 0) return;
    const gen = generation;
    const kind = nodes[0].kind;
    let sizes;
    try {
      const res = await fetch('/api/sizes', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
        body: JSON.stringify({ level: kind, uids: nodes.map((n) => first(n.data, UID_TAG[kind])) }),
      });
      if (!res.ok) return;
      sizes = (await res.json()).sizes || {};
    } catch {
      return;
    }
    if (gen !== generation) return;
    const parents = new Set();
    for (const node of nodes) {
      const size = sizes[first(node.data, UID_TAG[kind])];
      if (size === undefined) continue;
      node.size = size;
      refreshSize(node);
      if (node.parent && node.parent.kind === 'patient') parents.add(node.parent);
    }
    for (const patient of parents) refreshSize(patient);
  }

  function renderNode(node) {
    const toggle = el('span', { class: 'toggle', 'aria-hidden': 'true' });
    const row = el('div', { class: 'row' }, toggle, cells(node));
    row.style.setProperty('--depth', node.depth);

    const li = el('li', { role: 'treeitem', tabindex: '-1', 'aria-level': String(node.depth + 1) }, row);
    node.li = li;
    nodeOf.set(li, node);

    row.addEventListener('click', (e) => {
      focusNode(node);
      if (e.target === toggle) toggleNode(node);
    });
    row.addEventListener('dblclick', (e) => {
      if (e.target === toggle) return;
      if (node.kind === 'instance') showDump(node);
      else toggleNode(node);
    });

    updateNode(node);
    return li;
  }

  /** Bring a node's marker, ARIA state and children in line with its model. */
  function updateNode(node) {
    const li = node.li;
    if (!li) return;
    const toggle = li.querySelector(':scope > .row > .toggle');

    li.classList.toggle('stale', node.state === 'stale');
    if (expandable(node)) {
      li.setAttribute('aria-expanded', String(node.expanded));
      li.removeAttribute('aria-disabled');
    } else {
      li.removeAttribute('aria-expanded');
    }

    if (node.state === 'loading') {
      toggle.replaceChildren(el('span', { class: 'spinner' }));
      toggle.classList.remove('leaf');
    } else if (node.kind === 'instance') {
      toggle.textContent = '';
      toggle.classList.add('leaf');
    } else if (node.state === 'stale') {
      toggle.textContent = '×';
      toggle.classList.add('leaf');
      li.setAttribute('aria-disabled', 'true');
      if (!li.querySelector(':scope > .row > .note')) {
        li.querySelector(':scope > .row').append(
          el('span', { class: 'note', text: 'no longer in the archive' }));
      }
    } else {
      toggle.textContent = node.expanded ? '[−]' : '[+]';
      toggle.classList.remove('leaf');
    }

    let group = li.querySelector(':scope > ul');
    if (node.expanded && node.children) {
      if (!group) {
        group = el('ul', { role: 'group' });
        li.append(group);
      }
      group.replaceChildren(...node.children.map((child) => child.li || renderNode(child)));
      if (node.more) {
        const more = el('button', { type: 'button', class: 'small', text: 'Load more' });
        more.addEventListener('click', () => load(node, true));
        const msg = el('li', { class: 'message-row', role: 'none' },
          `${plural(node.children.length, node.children[0]?.kind === 'series' ? 'series' : 'instance',
            node.children[0]?.kind === 'series' ? 'series' : 'instances')} shown, more in the archive.`,
          more);
        msg.style.setProperty('--depth', node.depth + 1);
        group.append(msg);
      }
      group.hidden = false;
    } else if (group) {
      group.hidden = true;
    }

    const oldError = li.querySelector(':scope > .message-row.error');
    if (oldError) oldError.remove();
    if (node.state === 'error') {
      const retry = el('button', { type: 'button', class: 'small', text: 'Retry' });
      retry.addEventListener('click', () => load(node));
      const msg = el('div', { class: 'message-row error' }, node.error, retry);
      msg.style.setProperty('--depth', node.depth + 1);
      li.querySelector(':scope > .row').after(msg);
    }
  }

  function toggleNode(node) {
    if (!expandable(node) || node.state === 'loading') return;
    if (node.expanded) {
      node.expanded = false;
      updateNode(node);
      return;
    }
    if (node.children) {
      node.expanded = true;
      updateNode(node);
      return;
    }
    load(node);
  }

  /**
   * Query a study's series or a series' instances. With `more`, fetch the next
   * page after those already loaded.
   */
  async function load(node, more = false) {
    const gen = generation;
    const req = childRequest(node);
    const offset = more && node.children ? node.children.length : 0;
    node.state = 'loading';
    updateNode(node);

    let result;
    try {
      result = await qido(req, { limit: String(CHILD_LIMIT), offset: String(offset) });
    } catch (e) {
      if (gen !== generation) return;
      node.state = 'error';
      node.error = `Query failed: ${e.message}`;
      updateNode(node);
      return;
    }
    if (gen !== generation) return;

    if (!more && result.items.length === 0) {
      markStale(node);
      return;
    }

    const kind = node.kind === 'study' ? 'series' : 'instance';
    const children = result.items.map((obj) => makeNode(kind, node, obj, [req]));
    node.children = more ? node.children.concat(children) : children;
    node.more = result.truncated;
    sortChildren(node);
    node.state = 'loaded';
    node.expanded = true;
    updateNode(node);
    loadSizes(children);
    if (selected && isWithin(selected, node)) renderDetail();
  }

  /**
   * An expanded study or series without children has been removed since the
   * search listed it: the archive keeps no study or series records, only
   * instances, so an empty one cannot exist.
   */
  function markStale(node) {
    node.state = 'stale';
    node.expanded = false;
    node.children = null;
    updateNode(node);
    const again = el('button', { type: 'button', class: 'small', text: 'Search again' });
    again.addEventListener('click', () => submit());
    setStatus(
      el('span', {
        class: 'warn',
        text: `This ${node.kind} is no longer in the archive — it was removed after the search. `,
      }),
      again,
    );
    if (selected === node) renderDetail();
    if (selected) updateSendBar();
  }

  function isWithin(node, ancestor) {
    for (let n = node; n; n = n.parent) if (n === ancestor) return true;
    return false;
  }

  // ── Selection and keyboard ────────────────────────────────────────────────

  function focusNode(node, focus = true) {
    if (selected && selected.li) {
      selected.li.setAttribute('tabindex', '-1');
      selected.li.removeAttribute('aria-selected');
    }
    selected = node;
    node.li.setAttribute('tabindex', '0');
    node.li.setAttribute('aria-selected', 'true');
    if (focus) node.li.focus();
    renderDetail();
    updateSendBar();
  }

  function visibleItems() {
    return [...tree.querySelectorAll('[role="treeitem"]')].filter((li) => li.offsetParent !== null);
  }

  tree.addEventListener('keydown', (e) => {
    const node = selected;
    if (!node) return;
    const items = visibleItems();
    const index = items.indexOf(node.li);
    const go = (li) => li && focusNode(nodeOf.get(li));

    switch (e.key) {
      case 'ArrowDown': go(items[index + 1]); break;
      case 'ArrowUp': go(items[index - 1]); break;
      case 'Home': go(items[0]); break;
      case 'End': go(items[items.length - 1]); break;
      case 'ArrowRight':
        if (expandable(node) && !node.expanded) toggleNode(node);
        else if (node.expanded && node.children?.length) focusNode(node.children[0]);
        break;
      case 'ArrowLeft':
        if (node.expanded) toggleNode(node);
        else if (node.parent) focusNode(node.parent);
        break;
      case 'Enter':
      case ' ':
        if (node.kind === 'instance') showDump(node);
        else toggleNode(node);
        break;
      default:
        return;
    }
    e.preventDefault();
  });

  // ── Detail pane ───────────────────────────────────────────────────────────

  const LEVELS = [
    ['patient', 'Patient'],
    ['study', 'Study'],
    ['series', 'Series'],
    ['instance', 'Instance'],
  ];

  function renderDetail() {
    if (!selected) {
      detail.replaceChildren(el('p', { class: 'empty',
        text: 'Select an entry to see the queries and attributes of every level.' }));
      return;
    }

    const path = [];
    for (let n = selected; n; n = n.parent) path.unshift(n);

    const sections = LEVELS.map(([kind, title]) => {
      const node = path.find((n) => n.kind === kind);
      if (!node) {
        return el('section', { class: 'level unset' },
          el('h2', { text: title }),
          el('p', { class: 'empty', text: '—' }));
      }
      return el('section', { class: 'level' },
        el('h2', { text: title }),
        node.requests.map(renderRequest),
        node.kind === 'patient' && node.names.size > 1
          ? el('p', { class: 'warn', text: `This ID carries ${node.names.size} names: `
              + [...node.names].map(personName).join('; ') })
          : null,
        renderAttributes(node.data),
        node.state === 'stale'
          ? el('p', { class: 'warn', text: 'No longer in the archive: removed after the search.' })
          : null);
    });

    const actions = [];
    if (selected.kind !== 'instance' && selected.kind !== 'patient' && selected.state === 'loaded') {
      const reload = el('button', { type: 'button', text: `Query ${selected.kind === 'study' ? 'series' : 'instances'} again` });
      reload.addEventListener('click', () => {
        selected.children = null;
        selected.expanded = false;
        load(selected);
      });
      actions.push(reload);
    }

    detail.replaceChildren(...sections, actions.length ? el('div', { class: 'actions' }, actions) : '');
  }

  function renderRequest(req) {
    const url = requestUrl(req);
    const line = el('div', { class: 'line' },
      el('span', { text: 'GET' }),
      el('span', { class: 'url', text: url }));
    if (navigator.clipboard) {
      const copy = el('button', { type: 'button', class: 'small', text: 'Copy' });
      copy.addEventListener('click', () => {
        navigator.clipboard.writeText(new URL(url, location.href).href).then(
          () => { copy.textContent = 'Copied'; setTimeout(() => { copy.textContent = 'Copy'; }, 1200); },
          () => { copy.textContent = 'Failed'; });
      });
      line.append(copy);
    }
    const keys = [
      ...Object.entries(req.pathKeys).map(([k, v]) => [k, v, ' (path)']),
      ...Object.entries(req.params).map(([k, v]) => [k, v, '']),
    ];
    return el('div', { class: 'request' },
      line,
      keys.map(([k, v, where]) => el('div', { class: 'param' }, el('b', { text: k }), ` = ${v}${where}`)));
  }

  function renderAttributes(data) {
    const rows = Object.keys(data).sort().map((tag) => {
      const upper = tag.toUpperCase();
      const value = values(data, tag).join('\\');
      const cell = el('td', { class: 'value', text: value || '—' });
      if (upper === TAG.SOPClassUID && value) {
        sopClassName(value).then((name) => { if (name) cell.textContent = `${value} (${name})`; });
      }
      return el('tr', {},
        el('td', { class: 'tag', text: `(${upper.slice(0, 4)},${upper.slice(4)})` }),
        el('td', { class: 'name', text: KEYWORDS[upper] || '' }),
        cell);
    });
    return el('table', { class: 'attrs' }, el('tbody', {}, rows));
  }

  // ── Instance content ──────────────────────────────────────────────────────
  //
  // Every attribute of one instance, as the gateway reads it from the stored
  // file: tag, dictionary name, VR, VM and value, sequence items nested.

  const dumpDialog = document.getElementById('dump');
  const dumpInfo = document.getElementById('dump-info');
  const dumpNotes = document.getElementById('dump-notes');
  const dumpRows = document.getElementById('dump-rows');
  const dumpFilter = document.getElementById('dump-filter');
  let dumpGeneration = 0;

  document.getElementById('dump-close').addEventListener('click', () => dumpDialog.close());
  dumpDialog.addEventListener('close', () => {
    if (selected && selected.li) selected.li.focus();
  });
  // A click on the backdrop lands on the dialog itself.
  dumpDialog.addEventListener('click', (e) => {
    if (e.target === dumpDialog) dumpDialog.close();
  });

  function dumpRow(row) {
    const tr = el('tr', { class: row.tag === '(FFFE,E000)' ? 'item' : '' },
      el('td', { class: 'tag' }),
      el('td', { class: 'name', text: row.name }),
      el('td', { class: 'vr', text: row.vr }),
      el('td', { class: 'vm', text: row.vm }),
      el('td', { class: 'value', text: row.value }));
    const tag = tr.firstChild;
    tag.textContent = row.tag;
    tag.style.setProperty('padding-left', `${row.depth * 16}px`);
    tr.dataset.search = `${row.tag} ${row.name} ${row.value}`.toLowerCase();
    return tr;
  }

  function groupRow(title) {
    return el('tr', { class: 'group' }, el('td', { colspan: '5', text: title }));
  }

  function applyDumpFilter() {
    const needle = dumpFilter.value.trim().toLowerCase();
    for (const tr of dumpRows.children) {
      if (tr.classList.contains('group')) continue;
      tr.hidden = needle !== '' && !tr.dataset.search.includes(needle);
    }
  }
  dumpFilter.addEventListener('input', applyDumpFilter);

  async function showDump(node) {
    const gen = ++dumpGeneration;
    const sop = first(node.data, TAG.SOPInstanceUID);
    dumpInfo.textContent = sop;
    dumpNotes.textContent = '';
    dumpRows.replaceChildren(el('tr', {}, el('td', { colspan: '5' }, el('span', { class: 'spinner' }), ' Reading…')));
    dumpFilter.value = '';
    if (!dumpDialog.open) dumpDialog.showModal();
    dumpFilter.focus();

    let dump;
    try {
      const res = await fetch(`/api/instances/${encodeURIComponent(sop)}/dump`, {
        headers: { Accept: 'application/json' },
      });
      dump = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(dump.error || `${res.status} ${res.statusText}`);
    } catch (e) {
      if (gen !== dumpGeneration) return;
      dumpRows.replaceChildren(el('tr', {}, el('td', { colspan: '5', class: 'value', text: e.message })));
      return;
    }
    if (gen !== dumpGeneration) return;

    sopClassName(first(node.data, TAG.SOPClassUID)).then((name) => {
      if (gen === dumpGeneration) {
        dumpInfo.textContent = [name, sop, dump.transfer_syntax].filter(Boolean).join(' · ');
      }
    });
    dumpNotes.textContent = dump.notes.join(' ');
    const rows = [];
    if (dump.meta.length) {
      rows.push(groupRow('File Meta Information'), ...dump.meta.map(dumpRow));
    }
    rows.push(groupRow(`Dataset — ${plural(dump.rows.length, 'row')}`), ...dump.rows.map(dumpRow));
    dumpRows.replaceChildren(...rows);
    applyDumpFilter();
  }

  // ── Send ──────────────────────────────────────────────────────────────────
  //
  // The selected entry goes to a typed target: AET@host:port by C-STORE, or a
  // DICOMweb service root by STOW-RS. Targets used before are offered in the
  // drop-down; they live in this browser only.

  const sendForm = document.getElementById('send-form');
  const sendWhat = document.getElementById('send-what');
  const sendTarget = document.getElementById('send-target');
  const sendButton = document.getElementById('send-button');
  const sendTargets = document.getElementById('send-targets');
  const sends = document.getElementById('sends');
  const TARGETS_KEY = 'archive-browser.targets';
  const KEPT_TARGETS = 10;
  const TARGET_PATTERN = /^(https?:\/\/\S+|[^@\s\\]{1,16}@\S+:\d{1,5})$/i;

  function storedTargets() {
    try {
      const list = JSON.parse(localStorage.getItem(TARGETS_KEY) || '[]');
      return Array.isArray(list) ? list.filter((t) => typeof t === 'string') : [];
    } catch {
      return [];
    }
  }

  function renderTargets() {
    sendTargets.replaceChildren(...storedTargets().map((t) => el('option', { value: t })));
  }

  function rememberTarget(target) {
    const list = [target, ...storedTargets().filter((t) => t !== target)].slice(0, KEPT_TARGETS);
    try {
      localStorage.setItem(TARGETS_KEY, JSON.stringify(list));
    } catch {
      // Storage refused (private window): the drop-down just stays as it is.
    }
    renderTargets();
  }

  /** The scopes the selected entry stands for; a patient is its studies. */
  function sendItems(node) {
    if (!node || node.state === 'stale') return [];
    const study = (n) => first(n.data, TAG.StudyInstanceUID);
    switch (node.kind) {
      case 'patient':
        return node.children.filter((c) => c.state !== 'stale').map((c) => ({ study: study(c) }));
      case 'study':
        return [{ study: study(node) }];
      case 'series':
        return [{ study: study(node.parent), series: first(node.data, TAG.SeriesInstanceUID) }];
      default:
        return [{
          study: study(node.parent.parent),
          series: first(node.parent.data, TAG.SeriesInstanceUID),
          instance: first(node.data, TAG.SOPInstanceUID),
        }];
    }
  }

  function describe(node) {
    const d = node.data;
    switch (node.kind) {
      case 'patient':
        return `patient ${personName(first(d, TAG.PatientName))} (${plural(sendItems(node).length, 'study', 'studies')})`;
      case 'study':
        return `study ${date(first(d, TAG.StudyDate))} ${first(d, TAG.StudyDescription)}`.trim();
      case 'series':
        return `series #${first(d, TAG.SeriesNumber)} ${first(d, TAG.SeriesDescription)}`.trim();
      default:
        return `instance #${first(d, TAG.InstanceNumber)}`;
    }
  }

  function updateSendBar() {
    const items = sendItems(selected);
    if (!selected) {
      sendWhat.textContent = 'Select a patient, study, series or instance to send.';
    } else if (items.length === 0) {
      sendWhat.textContent = `The selected ${selected.kind} is no longer in the archive.`;
    } else {
      sendWhat.replaceChildren('Send ', el('b', { text: describe(selected) }), ' to');
    }
    sendButton.disabled = items.length === 0;
    deleteButton.disabled = items.length === 0;
    updateUrlButton();
  }

  sendTarget.addEventListener('input', () => sendTarget.removeAttribute('aria-invalid'));

  sendForm.addEventListener('submit', async (e) => {
    e.preventDefault();
    const target = sendTarget.value.trim();
    const items = sendItems(selected);
    if (!items.length) return;
    if (!TARGET_PATTERN.test(target)) {
      sendTarget.setAttribute('aria-invalid', 'true');
      sendTarget.focus();
      addSendLine(target || '(no target)', describe(selected),
        'Enter AET@host:port for C-STORE or http(s)://host:port/path for STOW-RS.', 'failure');
      return;
    }

    const what = describe(selected);
    const line = addSendLine(target, what, 'starting…', '');
    let answer;
    try {
      const res = await fetch('/api/send', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
        body: JSON.stringify({ target, items }),
      });
      answer = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(answer.error || `${res.status} ${res.statusText}`);
    } catch (err) {
      setSendLine(line, target, what, err.message, 'failure');
      return;
    }
    rememberTarget(target);
    pollSend(answer.id, line, target, what);
  });

  function addSendLine(target, what, text, state) {
    const line = el('li');
    setSendLine(line, target, what, text, state);
    sends.prepend(line);
    while (sends.children.length > 5) sends.lastElementChild.remove();
    return line;
  }

  function setSendLine(line, target, what, text, state) {
    line.className = state;
    line.replaceChildren(
      `${what} → `,
      el('span', { class: 'target', text: target }),
      ': ',
      el('span', { class: 'outcome', text }));
  }

  async function pollSend(id, line, target, what) {
    for (;;) {
      let job;
      try {
        const res = await fetch(`/api/send/${id}`, { headers: { Accept: 'application/json' } });
        if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
        job = await res.json();
      } catch (err) {
        setSendLine(line, target, what, `lost track of the send: ${err.message}`, 'failure');
        return;
      }

      const counts = [
        `${job.completed} sent`,
        job.failed ? `${job.failed} failed` : '',
        job.warning ? `${job.warning} with warnings` : '',
      ].filter(Boolean).join(', ');
      const gone = job.not_found.length
        ? ` — no longer in the archive: ${job.not_found.join(', ')}`
        : '';

      if (job.state === 'running') {
        setSendLine(line, target, what, `${job.protocol}, ${counts}…`, '');
        await new Promise((r) => setTimeout(r, 500));
        continue;
      }
      const verdict = { success: 'done', warning: 'done with problems', failure: 'failed' }[job.state];
      const reason = job.error ? ` — ${job.error}` : '';
      const hint = job.state === 'failure' && !job.error && !job.not_found.length
        ? ' — see the gateway log for why' : '';
      setSendLine(line, target, what, `${job.protocol} ${verdict}: ${counts}${gone}${reason}${hint}`, job.state);
      return;
    }
  }

  renderTargets();

  // ── Delete ────────────────────────────────────────────────────────────────
  //
  // Removes the selected entry's files from the archive, as the non-standard
  // DICOMweb DELETE does, and only where [archive] allow_delete permits it.

  const deleteButton = document.getElementById('delete-button');
  const allowDelete = document.querySelector('meta[name="allow-delete"]')?.content === 'true';
  deleteButton.hidden = !allowDelete;

  /**
   * A patient is every study stored under its ID — not only the ones this
   * search happened to find by name — so they are asked for afresh. A
   * patient without an ID, or one whose ID QIDO would read as a pattern, is
   * the studies shown.
   */
  async function patientStudies(node) {
    const id = first(node.data, TAG.PatientID);
    if (!id || /[*?\\]/.test(id)) return sendItems(node);
    const { items } = await qido(request(`${BASE}/studies`, {}, { PatientID: id, limit: '2000' }));
    return items
      .filter((obj) => first(obj, TAG.PatientID) === id)
      .map((obj) => ({ study: first(obj, TAG.StudyInstanceUID) }));
  }

  deleteButton.addEventListener('click', async () => {
    const node = selected;
    if (!node || !allowDelete) return;

    let items;
    try {
      items = node.kind === 'patient' ? await patientStudies(node) : sendItems(node);
    } catch (e) {
      setStatus(el('span', { class: 'error', text: `Delete not started: ${e.message}` }));
      return;
    }
    if (!items.length) return;

    const what = node.kind === 'patient'
      ? `patient ${personName(first(node.data, TAG.PatientName))}`
        + ` (ID ${first(node.data, TAG.PatientID) || 'none'}) — ${plural(items.length, 'study', 'studies')}`
      : describe(node);
    if (!window.confirm(`Delete ${what} from the archive?\n\nThe files are removed. This cannot be undone.`)) {
      return;
    }

    deleteButton.disabled = true;
    setStatus(el('span', { class: 'spinner' }), ` Deleting ${what}…`);
    let answer;
    try {
      const res = await fetch('/api/delete', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
        body: JSON.stringify({ items }),
      });
      answer = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(answer.error || `${res.status} ${res.statusText}`);
    } catch (e) {
      setStatus(el('span', { class: 'error', text: `Delete failed: ${e.message}` }));
      updateSendBar();
      return;
    }

    removeNode(node);
    const gone = answer.not_found.length
      ? ` ${plural(answer.not_found.length, 'entry', 'entries')} had already been removed.`
      : '';
    setStatus(`Deleted ${what}: ${plural(answer.deleted, 'instance')} removed.${gone}`);
  });

  /**
   * Take a deleted node out of the tree. A parent left without children goes
   * too — the archive holds no empty study or series — unless the server has
   * more children of it than were loaded. Counts on the way up are dropped
   * rather than shown wrong.
   */
  function removeNode(node) {
    const parent = node.parent;
    node.li.remove();
    if (!parent) {
      clearSelection();
      const top = tree.querySelector(':scope > [role="treeitem"]');
      if (top) {
        focusNode(nodeOf.get(top));
      } else {
        treeEmpty.hidden = false;
        treeEmpty.textContent = 'Nothing left from this search.';
      }
      return;
    }
    parent.children = parent.children.filter((c) => c !== node);
    if (parent.children.length === 0 && !parent.more) {
      removeNode(parent);
      return;
    }
    for (let n = parent; n; n = n.parent) {
      for (const kw of ['NumberOfStudyRelatedSeries', 'NumberOfStudyRelatedInstances',
        'NumberOfSeriesRelatedInstances']) {
        delete n.data[TAG[kw]];
      }
      delete n.size;
      refreshRow(n);
      if (n.kind !== 'patient') loadSizes([n]);
    }
    focusNode(parent);
  }

  function refreshRow(node) {
    const row = node.li.querySelector(':scope > .row');
    const toggle = row.firstChild;
    row.replaceChildren(toggle, ...cells(node).filter(Boolean));
  }

  function clearSelection() {
    selected = null;
    renderDetail();
    updateSendBar();
  }

  // ── Create URL ────────────────────────────────────────────────────────────
  //
  // The WADO-RS URL of the selected study, series or instance on this
  // gateway's DICOMweb frontend. A patient has none: WADO-RS starts at studies.

  const urlButton = document.getElementById('url-button');
  const urlDialog = document.getElementById('url-dialog');
  const urlWhat = document.getElementById('url-what');
  const urlText = document.getElementById('url-text');
  const urlCopy = document.getElementById('url-copy');
  const urlNote = document.getElementById('url-note');
  const wado = (() => {
    try {
      return JSON.parse(document.querySelector('meta[name="wado"]')?.content || 'null');
    } catch {
      return null;
    }
  })();

  if (!wado) {
    urlButton.title = 'This gateway serves no WADO-RS: it has no DICOMweb frontend, or WADO is switched off.';
  }

  function updateUrlButton() {
    urlButton.disabled = !wado || !selected || selected.kind === 'patient' || sendItems(selected).length === 0;
  }

  function wadoUrl(node) {
    const [item] = sendItems(node);
    // A frontend on every interface is reached by the name this page was.
    const host = wado.host ?? (location.hostname.includes(':') ? `[${location.hostname}]` : location.hostname);
    let path = `${wado.path}/studies/${encodeURIComponent(item.study)}`;
    if (item.series) path += `/series/${encodeURIComponent(item.series)}`;
    if (item.instance) path += `/instances/${encodeURIComponent(item.instance)}`;
    return `${wado.scheme}://${host}:${wado.port}${path}`;
  }

  urlButton.addEventListener('click', () => {
    if (urlButton.disabled) return;
    urlText.value = wadoUrl(selected);
    urlWhat.textContent = describe(selected);
    urlNote.textContent = wado.auth
      ? 'The DICOMweb frontend requires a bearer token (Authorization: Bearer …) for this URL.'
      : '';
    urlCopy.textContent = 'Copy';
    urlDialog.showModal();
    urlText.select();
  });

  urlCopy.addEventListener('click', async () => {
    urlText.select();
    try {
      await navigator.clipboard.writeText(urlText.value);
      urlCopy.textContent = 'Copied';
    } catch {
      // No clipboard API (not a secure context): the older command still works.
      urlCopy.textContent = document.execCommand('copy') ? 'Copied' : 'Press Ctrl+C';
    }
  });

  document.getElementById('url-close').addEventListener('click', () => urlDialog.close());
  urlDialog.addEventListener('click', (e) => {
    if (e.target === urlDialog) urlDialog.close();
  });
  urlDialog.addEventListener('close', () => {
    if (selected && selected.li) selected.li.focus();
  });

  // ── Wiring ────────────────────────────────────────────────────────────────

  function submit() {
    const term = input.value.trim();
    if (!term) {
      input.focus();
      return;
    }
    // The search is kept in the address, so a reload or a shared link repeats it.
    const url = new URL(location.href);
    url.searchParams.set('q', term);
    history.replaceState(null, '', url);
    runSearch(term);
  }

  form.addEventListener('submit', (e) => {
    e.preventDefault();
    submit();
  });

  const initial = new URLSearchParams(location.search).get('q');
  if (initial) {
    input.value = initial;
    submit();
  } else {
    input.focus();
  }
})();
