(() => {
  'use strict';
  const $ = id => document.getElementById(id);
  const api = `/api/${document.body.dataset.role}/opinions`;
  let offset = 0, query = '', record = new URL(location.href).searchParams.get('record') || '';
  let current, pictures = [], generation = 0, saving = false;

  function element(tag, text = '') {
    const node = document.createElement(tag);
    node.textContent = text;
    return node;
  }
  function button(text, action) {
    const node = element('button', text);
    node.type = 'button'; node.className = 'btn tonal'; node.onclick = action;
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
    if (res.status === 401) { location.href = document.querySelector('#workspace > a').href; throw Error('请重新登录'); }
    if (res.status === 403 && !options.method) {
      $('board').hidden = true; $('records').replaceChildren(); $('editor').close();
    }
    if (!res.ok) {
      const json = await res.json().catch(() => ({}));
      throw Error(typeof json.detail === 'string' ? json.detail : `请求失败（${res.status}）`);
    }
    return res.json();
  }
  function card(item, manage) {
    const node = element('article');
    const desc = element('p', item.description); desc.className = 'description';
    node.append(element('h2', item.title), element('small', `${item.created_at} · 登记人：${item.author}`), desc);
    if (item.url) node.append(link('打开原帖 ↗', item.url));
    const gallery = element('p'); gallery.className = 'images';
    for (const id of item.images) {
      const src = imageUrl(id), full = link('', src); full.append(image(src)); gallery.append(full);
    }
    const actions = element('div'); actions.className = 'tools';
    if (item.editable) actions.append(button('编辑', () => edit(item)));
    if (manage) actions.append(button('删除', async () => {
      if (!confirm(`删除「${item.title}」及其截图？此操作不可撤销。`)) return;
      try { await request(`/${item.id}?revision=${item.revision}`, {method: 'DELETE'}); await load(); }
      catch (err) { $('notice').textContent = err.message; }
    }));
    node.append(gallery, actions); return node;
  }
  async function load() {
    const token = ++generation;
    try {
      const params = new URLSearchParams({offset, q: query});
      if (record) params.set('record', record);
      const page = await request(`?${params}`);
      if (token !== generation) return;
      $('board').hidden = false;
      $('notice').textContent = page.records.length ? '' : '暂无符合条件的站内记录。';
      $('records').replaceChildren(...page.records.map(item => card(item, page.manage)));
      $('prev').disabled = offset === 0; $('next').disabled = !page.more;
    } catch (err) { if (token === generation) $('notice').textContent = err.message; }
  }
  function previews() {
    $('previews').replaceChildren(...pictures.map(pic => {
      const node = element('div'); node.append(image(pic.src), button('移除', () => {
        pictures = pictures.filter(x => x !== pic);
        if (pic.file) URL.revokeObjectURL(pic.src);
        previews();
      })); return node;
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
      for (const row of matches) $('duplicates').append(link(row.title, `?record=${row.id}`), ' ');
    }
    return matches;
  }
  $('url').onblur = () => duplicates().catch(err => { $('error').textContent = err.message; });
  $('files').onchange = () => { add(Array.from($('files').files)); $('files').value = ''; };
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
        history.replaceState(null, '', location.pathname);
      }
      $('editor').close(); await load();
    } catch (err) { $('error').textContent = err.message; }
    finally { saving = false; $('save').disabled = $('cancel').disabled = false; }
  };
  $('cancel').onclick = () => $('editor').close(); $('new').onclick = () => edit(null);
  $('search').onsubmit = event => {
    event.preventDefault(); record = ''; offset = 0; query = $('query').value.trim();
    history.replaceState(null, '', location.pathname); load();
  };
  $('prev').onclick = () => { offset = Math.max(0, offset - 25); load(); };
  $('next').onclick = () => { offset += 25; load(); };
  load();
})();
