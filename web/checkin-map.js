// The AMap picker uses GCJ-02 (longitude first); check-in centers use WGS84.
function checkinMapOffset(longitude, latitude) {
  if (longitude < 72.004 || longitude > 137.8347 || latitude < 0.8293 || latitude > 55.8271) return [0, 0];
  const x = longitude - 105, y = latitude - 35;
  const wave = cycles => Math.sin(cycles * Math.PI);
  const common = (20 * wave(6 * x) + 20 * wave(2 * x)) * 2 / 3;
  const north = -100 + 2*x + 3*y + 0.2*y*y + 0.1*x*y + 0.2*Math.sqrt(Math.abs(x)) + common
    + (20*wave(y) + 40*wave(y/3) + 160*wave(y/12) + 320*wave(y/30)) * 2/3;
  const east = 300 + x + 2*y + 0.1*x*x + 0.1*x*y + 0.1*Math.sqrt(Math.abs(x)) + common
    + (20*wave(x) + 40*wave(x/3) + 150*wave(x/12) + 300*wave(x/30)) * 2/3;
  const radians = latitude * Math.PI / 180;
  const eccentricitySquared = 0.006693421622965943;
  const majorAxis = 6378245;
  const factor = 1 - eccentricitySquared * Math.sin(radians) ** 2;
  return [east * 180 * Math.sqrt(factor) / (majorAxis * Math.cos(radians) * Math.PI),
    north * 180 * factor ** 1.5 / (majorAxis * (1 - eccentricitySquared) * Math.PI)];
}

function checkinMapToWgs(lon, lat) {
  let longitude = lon, latitude = lat;
  // Invert the local offset at the estimated WGS84 point, not at the map point.
  for (let iteration = 0; iteration < 5; iteration++) {
    const [east, north] = checkinMapOffset(longitude, latitude);
    longitude = lon - east;
    latitude = lat - north;
  }
  return {longitude: Number(longitude.toFixed(7)), latitude: Number(latitude.toFixed(7))};
}

function openCheckinMap(center, config, select) {
  const dialog = $('checkinMapDialog');
  const host = $('checkinMapFrame');
  const input = $('checkinMapPoint');
  const status = $('checkinMapStatus');
  const origin = 'https://m.amap.com';
  let frame;
  input.value = '';
  status.textContent = config ? '在地图上选择地点，核对后点击「使用此位置」。'
    : '本站尚未配置内嵌地图，请使用上方拾取器。若仅显示两位小数，请登录高德认证账号后再取点。';
  function receive(event) {
    if (event.origin !== origin || event.source !== frame?.contentWindow || typeof event.data?.location !== 'string') return;
    input.value = event.data.location;
    status.textContent = event.data.name || '已选中地图位置。';
  }
  if (config) {
    // Always pass a center so the picker does not need the device location.
    let mapCenter = '113.391,23.040'; // University Town campus, initial view only.
    if (center) {
      const [east, north] = checkinMapOffset(center.longitude, center.latitude);
      mapCenter = `${(center.longitude + east).toFixed(6)},${(center.latitude + north).toFixed(6)}`;
    }
    const params = new URLSearchParams({...config, center: mapCenter, zoom: '17'});
    frame = document.createElement('iframe');
    frame.title = '高德地图选址';
    frame.referrerPolicy = 'origin';
    frame.onload = () => frame.contentWindow?.postMessage('hello', origin);
    frame.src = `${origin}/picker/?${params}`;
    window.addEventListener('message', receive);
    host.replaceChildren(frame);
  }
  $('cancelCheckinMap').onclick = () => dialog.close();
  $('checkinMapForm').onsubmit = event => {
    event.preventDefault();
    const match = /^\s*(-?\d+(?:\.\d+)?)\s*[,，]\s*(-?\d+(?:\.\d+)?)\s*$/.exec(input.value);
    if (!match || Math.abs(Number(match[1])) > 180 || Math.abs(Number(match[2])) > 90) {
      status.textContent = '请输入有效的高德坐标，经度在前，纬度在后，用逗号分隔。';
      input.focus();
      return;
    }
    if (match.slice(1).every(value => (value.split('.')[1] || '').length <= 2)) {
      status.textContent = '坐标精度不足以区分楼宇。请在地图上重新选点，或在值班室使用设备定位。';
      input.focus();
      return;
    }
    select(checkinMapToWgs(Number(match[1]), Number(match[2])));
    dialog.close();
  };
  dialog.onclose = () => {
    window.removeEventListener('message', receive);
    host.replaceChildren();
  };
  dialog.showModal();
}
