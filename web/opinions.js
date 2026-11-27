(() => {
  'use strict';
  const page = document.getElementById('opinionsPage');
  const $ = part => page.querySelector(`[data-part="${part}"]`);
  const admin = document.body.dataset.admin === 'true';
  const api = `/api/${admin ? 'admin' : 'member'}/opinions`;
  let offset = 0, query = '', record = new URL(location.href).searchParams.get('record') || '';
  let current, pictures = [], generation = 0, saving = false;

  function element(tag, text = '') {
    const node = document.createElement(tag);
    node.textContent = text;
    return node;
  }
  function button(text, action, icon, style = 'tonal') {
    const node = element('button', text);
    node.type = 'button'; node.className = `btn ${style}`; node.onclick = action; node.dataset.icon = icon;
    return node;
  }
  function link(text, href) {
    const node = element('a', text);
    node.href = href; node.target = '_blank'; node.rel = 'noopener noreferrer';
    return node;
  }
  function image(src) {
    const img = element('img'); img.src = src; img.alt = '内容截图'; img.loading = 'lazy';
    return img;
  }
  function imageUrl(id) { return `${api}/images/${encodeURIComponent(id)}`; }

  async function request(path, options = {}) {
    const res = await fetch(api + path, {...options, headers: {'X-Opinion-Request': '1'}, cache: 'no-store'});
    if (res.status === 401) { location.reload(); throw Error('请重新登录'); }
    if (res.status === 403 && !options.method) {
      $('board').hidden = true; $('records').replaceChildren(); $('editor').close();
      notice('当前账号没有舆情登记权限，可继续使用上方的旧版腾讯文档。');
      throw Error($('notice').textContent);
    }
    if (!res.ok) {
      const json = await res.json().catch(() => ({}));
      throw Error(typeof json.detail === 'string' ? json.detail : `请求失败（${res.status}）`);
    }
    return res.json();
  }
  function card(item, manage) {
    const node = element('article');
    node.className = 'card opinion-record';
    const desc = element('p', item.description); desc.className = 'opinion-description';
    const meta = element('div'); meta.className = 'opinion-meta';
    const time = element('time', item.created_at.slice(0, 16).replace('T', ' '));
    time.dateTime = item.created_at;
    meta.append(time, element('span', `登记人：${item.author}`));
    node.append(element('h3', item.title), meta, desc);
    const gallery = element('div'); gallery.className = 'opinion-images';
    for (const id of item.images) {
      const src = imageUrl(id), full = link('', src); full.append(image(src)); gallery.append(full);
    }
    const actions = element('div'); actions.className = 'opinion-actions';
    if (item.url) {
      const source = link('打开原帖', item.url); source.className = 'btn tonal'; source.dataset.icon = 'open-in-new';
      actions.append(source);
    }
    if (item.editable) actions.append(button('编辑', () => edit(item), 'pencil-outline', 'ghost'));
    if (manage) actions.append(button('删除', () => openDeleteConfirm({
      title: '删除舆情记录', body: `删除「${item.title}」及其截图？此操作不可撤销。`,
      submit: () => request(`/${item.id}?revision=${item.revision}`, {method: 'DELETE'}), onDone: load,
    }), 'delete-outline', 'ghost'));
    node.append(gallery, actions); return node;
  }
  function notice(text) {
    $('notice').hidden = !text;
    $('notice').textContent = text;
  }
  async function load() {
    const token = ++generation;
    try {
      const params = new URLSearchParams({offset, q: query});
      if (record) params.set('record', record);
      const page = await request(`?${params}`);
      if (token !== generation) return;
      $('board').hidden = false;
      notice('');
      $('records').replaceChildren(...page.records.map(item => card(item, page.manage)));
      if (!page.records.length) {
        const empty = element('div'); empty.className = 'empty';
        const filtered = record || query;
        empty.append(element('h2', filtered ? '没有找到记录' : '还没有交班记录'),
          element('p', filtered ? '试试其他关键词，或清空搜索查看全部记录。' : '点击「新增记录」，留下第一条帖子或截图。'));
        $('records').append(empty);
      }
      $('pages').hidden = !offset && !page.more;
      $('page').textContent = `第 ${Math.floor(offset / 25) + 1} 页`;
      $('prev').disabled = offset === 0; $('next').disabled = !page.more;
    } catch (err) { if (token === generation) notice(err.message); }
  }
  function previews() {
    $('count').textContent = `${pictures.length} / 6`;
    $('choose').disabled = pictures.length >= 6;
    $('previews').replaceChildren(...pictures.map((pic, index) => {
      const node = element('div'); node.className = 'opinion-preview';
      const remove = button('', () => {
        pictures = pictures.filter(x => x !== pic);
        if (pic.file) URL.revokeObjectURL(pic.src);
        previews();
      }, 'close', 'tonal icon-btn');
      remove.setAttribute('aria-label', `移除第 ${index + 1} 张截图`);
      node.append(image(pic.src), remove); return node;
    }));
  }
  function edit(item) {
    // UUID on the client keeps a retry after a lost response from creating a second row.
    const bytes = crypto.getRandomValues(new Uint8Array(16));
    current = item || {id: Array.from(bytes, b => b.toString(16).padStart(2, '0')).join(''), revision: 0};
    $('entry').reset(); $('error').textContent = ''; $('duplicates').replaceChildren();
    $('heading').textContent = item ? '编辑记录' : '新增记录';
    for (const key of ['title', 'url', 'description']) $(key).value = current[key] || '';
    pictures = (current.images || []).map(id => ({id, src: imageUrl(id)}));
    previews(); $('editor').showModal();
  }
  function add(files) {
    if (pictures.length + files.length > 6 || files.some(f => f.size > 5 * 1024 * 1024)) {
      $('error').textContent = '最多 6 张，每张不超过 5 MiB'; return;
    }
    pictures.push(...files.map(file => ({file, src: URL.createObjectURL(file)})));
    $('error').textContent = ''; previews();
  }
  async function duplicates() {
    const url = $('url').value.trim(), entry = current;
    $('duplicates').replaceChildren();
    if (!url || !$('url').validity.valid) return [];
    const page = await request(`?${new URLSearchParams({url})}`);
    if (entry !== current || url !== $('url').value.trim()) return [];
    const matches = page.records.filter(r => r.id !== entry.id);
    if (matches.length) {
      $('duplicates').textContent = '同一链接已有登记：';
      for (const row of matches) $('duplicates').append(link(row.title, `?view=opinions&record=${row.id}`), ' ');
    }
    return matches;
  }
  $('url').onblur = () => duplicates().catch(err => { $('error').textContent = err.message; });
  $('files').onchange = () => { add(Array.from($('files').files)); $('files').value = ''; };
  $('choose').onclick = () => $('files').click();
  $('editor').onpaste = event => {
    const files = Array.from(event.clipboardData.files);
    if (files.length) { event.preventDefault(); add(files); }
  };
  $('editor').onclose = () => { pictures.forEach(p => { if (p.file) URL.revokeObjectURL(p.src); }); pictures = []; };
  $('editor').oncancel = event => { if (saving) event.preventDefault(); };
  $('entry').onsubmit = async event => {
    event.preventDefault(); if (saving) return;
    if (!$('url').value.trim() && !pictures.length) { $('error').textContent = '请提供原帖链接或截图'; return; }
    saving = true; $('save').disabled = $('cancel').disabled = true;
    try {
      const matches = await duplicates();
      if (matches.length && !confirm('已有相同原帖链接的记录，仍要保存本次登记吗？')) return;
      const form = new FormData();
      for (const key of ['title', 'url', 'description']) form.append(key, $(key).value);
      for (const pic of pictures) {
        if (pic.file) form.append('images', pic.file); else form.append('keep', pic.id);
      }
      await request(`/${current.id}?revision=${current.revision}`, {method: 'PUT', body: form});
      if (!current.revision) {
        record = ''; query = ''; offset = 0; $('query').value = '';
        history.replaceState(null, '', '?view=opinions');
      }
      $('editor').close(); await load();
    } catch (err) { $('error').textContent = err.message; }
    finally { saving = false; $('save').disabled = $('cancel').disabled = false; }
  };
  $('cancel').onclick = () => $('editor').close(); $('new').onclick = () => edit(null);
  $('search').onsubmit = event => {
    event.preventDefault(); record = ''; offset = 0; query = $('query').value.trim();
    history.replaceState(null, '', '?view=opinions'); load();
  };
  $('prev').onclick = () => { offset = Math.max(0, offset - 25); load(); };
  $('next').onclick = () => { offset += 25; load(); };
  const tab = document.getElementById('opinionsTab');
  tab.onclick = () => {
    if (admin) showPage('opinions'); else showMemberPage('opinions');
    if (!record) history.replaceState(null, '', '?view=opinions');
    if ($('board').hidden) notice('正在加载交班记录…');
    load();
  };
  new MutationObserver(() => {
    if (page.hidden && new URL(location.href).searchParams.get('view') === 'opinions') {
      record = ''; history.replaceState(null, '', location.pathname);
    }
  }).observe(page, {attributes: true, attributeFilter: ['hidden']});
  if (new URL(location.href).searchParams.get('view') === 'opinions' && page.hidden) tab.click();
})();
