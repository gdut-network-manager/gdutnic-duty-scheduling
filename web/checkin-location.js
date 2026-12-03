// Called only from an explicit member or administrator button press.
async function readCheckinLocation() {
  if (!window.isSecureContext || !navigator.geolocation) {
    throw new Error('当前页面无法定位，请用手机系统浏览器打开本站的 HTTPS 地址。');
  }
  return new Promise((resolve, reject) => {
    navigator.geolocation.getCurrentPosition(({coords, timestamp}) => resolve({
      latitude: coords.latitude, longitude: coords.longitude, accuracy: coords.accuracy, timestamp,
    }), error => {
      const messages = {
        1: '未获得定位权限。可在系统和浏览器设置中允许本站使用位置，或改用 IP 签到。',
        2: '暂时无法取得位置。请检查系统定位服务，或移到窗边重试。',
        3: '定位超时。请在信号较好的位置重试。',
      };
      reject(new Error(messages[error.code] || '无法取得位置，请重试。'));
    }, {enableHighAccuracy: true, maximumAge: 0, timeout: 15000});
  });
}
