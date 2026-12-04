(() => {
  const form = $('checkinAccessForm');
  let loading = false;
  let center = null;
  let pickerConfig = null;
  function showCenter(point) {
    center = point;
    $('checkinCenter').value = point ? `${point.latitude}, ${point.longitude}` : '';
  }
  function paint({rules: data, network_access: access}) {
    for (const kind of ['checkin', 'field']) {
      form.elements[kind + '_mode'].value = data[kind].mode;
      form.elements[kind + '_entries'].value = data[kind].entries;
    }
    $('locationEnabled').checked = data.location.enabled;
    showCenter(data.location.center);
    $('checkinRadius').value = data.location.radius ?? '';
    $('centerStatus').textContent = '';
    $('checkinAccessPeer').textContent = `当前来源 IP：${access.ip}；打卡：${access.checkin ? '允许' : '禁止'}；外勤：${access.field ? '允许' : '禁止'}。`;
  }
  window.loadCheckinAccess = async () => {
    if (window.settingsIsDirty?.('checkinAccessForm')) return;
    if (loading || locating || $('checkinMapDialog').open) return;
    loading = true;
    const controls = [...form.elements];
    controls.forEach(control => control.disabled = true);
    $('checkinAccessStatus').textContent = '正在加载网络规则…';
    try {
      const data = await api('/api/admin/checkin-access');
      paint(data);
      pickerConfig = data.amap_picker;
      $('checkinAccessStatus').textContent = '';
      window.markSettingsClean?.('checkinAccessForm');
    } catch (err) { $('checkinAccessStatus').textContent = err.message; return {status:err.status}; }
    finally {
      // Re-enable even after a failed read, so the operator can retry or save.
      controls.forEach(control => control.disabled = false);
      loading = false;
    }
  };
  let locating = false;
  $('pickCheckinCenter').onclick = () => {
    if (loading || locating) return;
    openCheckinMap(center, pickerConfig, point => {
      showCenter(point);
      $('centerStatus').textContent = '已从地图选点，保存打卡设置后生效。';
    });
  };
  $('captureCheckinCenter').onclick = async () => {
    if (loading || locating) return;
    locating = true;
    const button = $('captureCheckinCenter');
    button.disabled = true;
    $('pickCheckinCenter').disabled = true;
    $('centerStatus').textContent = '正在获取值班室位置…';
    try {
      const point = await readCheckinLocation();
      showCenter({latitude: point.latitude, longitude: point.longitude});
      $('centerStatus').textContent = `本次精度约 ${Math.ceil(point.accuracy)} 米。可重新取点；保存设置后生效。`;
    } catch (err) { $('centerStatus').textContent = err.message; }
    finally { locating = false; button.disabled = false; $('pickCheckinCenter').disabled = false; }
  };
  form.onsubmit = async event => {
    event.preventDefault();
    if (locating || loading) { $('checkinAccessStatus').textContent = '请等待取点或加载完成后再保存。'; return; }
    const submit = form.querySelector('[type=submit]');
    const body = Object.fromEntries(['checkin', 'field'].map(kind => [kind, {
      mode: form.elements[kind + '_mode'].value,
      entries: form.elements[kind + '_entries'].value,
    }]));
    body.location = {enabled: $('locationEnabled').checked, center,
      radius: $('checkinRadius').value === '' ? null : $('checkinRadius').valueAsNumber};
    submit.disabled = true;
    try {
      paint(await api('/api/admin/checkin-access', 'PUT', body));
      $('checkinAccessStatus').textContent = '打卡设置已保存。';
      window.announceCheckinSettings?.();
      return true;
    } catch (err) { $('checkinAccessStatus').textContent = err.message; return {status:err.status}; }
    finally { submit.disabled = false; }
  };
})();
