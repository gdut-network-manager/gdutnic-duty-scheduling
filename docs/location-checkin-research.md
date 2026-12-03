# 手机定位签到：现有考勤如何接入、何时可以采信

成员在自己的班次上选择「IP 签到」或「定位签到」，任选一种通过即完成同一次到岗签到。IP 方式主要供值班室电脑使用；定位方式主要供手机使用。两种方式适用相同的签到时间窗、迟到规则和考勤结果，不按设备类型限制选择。只有成员点击「定位签到」时才请求一次前台定位；打开页面、选择 IP 签到、签到后都不取位。第一版不需要地图、地址查询、原生 App 或后台定位。网页得到的是设备位置估计，不能单独证明本人在值班室，更不能证明持续在岗。[W3C Geolocation 草案][geo]

**当前只能确认浏览器策略这个阻塞点。** 2026-12-03，项目方实测公开生产首页 `GET /` 返回 `200` 和 `Permissions-Policy: camera=(), microphone=(), geolocation=()`。在隔离的 loopback 环境，Chromium 153.0.8010.12 + Playwright 已预授权，合成读数设为 `accuracy=20`；使用 `geolocation=()` 返回错误码 `1`，同环境仅改为 `geolocation=(self)` 后取得模拟读数。该对照未测已登录生产成员页、iOS、Android 或校园定位精度；20 米是实验输入，不是验收阈值。

## 现有入口与建议改动

以下按仓库版本 `ee8268c` 核对。“现状”是代码行为，右栏是拟议接法。

| 入口 | 现状 | 接入时如何保持原语义 |
| --- | --- | --- |
| 成员 HTML | [`server/app.py`：`index`、`security_headers`](../server/app.py) 中，未登录和已登录共用 `/`，前者可返回登录页，后者返回 `index.html`。中间件第 206 行用 `setdefault` 为响应设置全禁策略。 | 只在已认证、启用定位的成员工作页 **HTML 响应**显式设置 `camera=(), microphone=(), geolocation=(self)`；不按 `/` 路径放行，也不靠给 API 响应加头。保留登录、管理等页面的禁用策略和原有防嵌入限制。验收浏览器经过外层 Nginx、Ingress 后最终收到的头；应用内部响应不能代替此项。[MDN 策略说明][policy]、[仓库代理示例](nginx-attendance.gdutnic.com.conf) |
| 按钮与提交 | [`web/schedule.js`](../web/schedule.js) 目前无请求体 POST；每秒刷新未签到且不在提交中的按钮。[`web/checkin-window.js`](../web/checkin-window.js) 先判时间窗，再调用 [`web/member-network.js`](../web/member-network.js) 按 `network_access.checkin` 和 `duty` 禁用按钮。网络状态另在前台每 30 秒及切回页面时刷新。 | 同时调整首次渲染、每秒刷新和失败后恢复。若策略允许走定位，IP 不匹配仍应能点定位；没 `duty`、不在时间窗、正在取位或提交时不能重复发起。刷新网络/排班不触发定位。只有收到服务端成功结果才显示「已签到」。 |
| 打卡规则 | [`server/checkin_access.py`](../server/checkin_access.py) 分开管理 `checkin`、`field`；规则缺失或损坏会退回空 `exclude`，对所有来源返回允许。`GET /api/network-access` 返回 IP 与两项网络判断。管理端由 `checkin_manage` 保护 `GET/PUT /api/admin/checkin-access`，[旧表单](../web/checkin-access.js) 同时提交两种 IP 规则。 | 旧配置继续原行为；引入定位需显式启用。服务端应另外告知已登录成员本班次允许哪些签到方式，不把公共的网络状态接口改成班次授权接口。建议地点/策略单独保存或做兼容更新，旧表单保存 IP 时不能清空地点。外勤登记 `POST /api/member/field-duty` 仍按自己的规则。 |
| 签到写入 | [`server/app.py`：`schedule_check_in`](../server/app.py) 的 `POST /api/schedules/{shift_id}/check-in` 从会话取成员并验 `duty`，目前强制 IP，再调用 [`check_in_with_chain`](../server/schedule_store.py)。后者在写事务内核对本人排班、签到时间窗，保留已有 `checked_at`，处理当天相邻配对连班，发布考勤更新。响应为 `checked_at`、`chained`。 | 在同一入口按该班次策略判定凭据，再走原事务，保留返回字段、迟到/旷班规则及通知。定位失败不产生签到。若允许跨地点连班，要事先确定原连签政策是否仍适用；自动连签只代表沿用首班判定，不应生成第二条独立定位证明。 |
| 复核与历史 | [`PUT /api/admin/overview/attendance`](../server/app.py) 需 `attendance_edit` 权限并记操作日志；[`set_member_status`](../server/overview.py) 修改 `status_override`、`final_status`，不写 `checked_at`。[班次和归档](../server/schedule_store.py) 的 `location` 是排班地点文本；可见班次会带同班成员状态。 | 为申诉提供班次和联系入口。管理员核实后用既有功能改判，无需补写设备时间或坐标。别把手机坐标写进班次 `location`、归档、同班成员列表或操作日志。 |

**服务端只核验成员选中的方式。** 选择 IP 时核对请求来源是否命中明确配置的值班室 IP 或网段，不请求位置；选择定位时判断本次读数是否满足班次围栏，不要求手机接入值班室网络。一种方式失败时提示原因，由成员决定是否换另一种，不自动弹定位授权。两条路径共用权限、本人排班和时间窗检查，成功后共用同一条考勤记录；切换方式重试不能重复记账或覆盖首次签到时间。

启用双方式前，应核对值班室电脑经过可信代理后实际可见的出口 IP（见 [`security.client_key`](../server/security.py)），以及其他场所是否共用该出口。当前默认空 `exclude`、损坏配置的回退值及一般的「不在黑名单」均不能证明命中值班室网络。尚未配置可信网段时，界面应明确提示 IP 方式不可用，定位方式仍可独立使用。

## 手机端能拿到什么

在成员主动选择定位方式后，用同源 HTTPS 顶层页面调用 `navigator.geolocation.getCurrentPosition()`。建议 `maximumAge: 0`，设置有限的取位 `timeout`；`enableHighAccuracy` 是偏好，可能耗时更长、耗电更多，不能强制 GPS 或提高已授予的精度。只读 `latitude`、`longitude`、`accuracy`（水平精度半径，米）和 `timestamp`（采样时间，Unix 毫秒）。不启动 `watchPosition`。等待用户授权和页面重新可见的时间不计入 API 的 `timeout`，所以界面要允许退出，取消后忽略晚到的回调，不能稍后自动提交。[W3C][geo]、[MDN 方法说明][getpos]

| 环境或现象 | 怎么判断、怎么让成员继续 |
| --- | --- |
| Android + Chrome | 系统定位、浏览器 App 的前台位置权限、站点权限分层生效。Android 11 起可仅本次允许，12 起可仅给大致位置。Chrome 可在当前站点的权限设置中修改。大致定位也可能返回成功，仍要看实际精度；无需申请后台权限。[Android 一次性授权][android11]、[精确/大致位置][android12]、[Chrome 站点设置][chrome] |
| iPhone + Safari | 检查系统「隐私与安全性 → 定位服务」、Safari 的位置权限/精确位置，以及 Safari 该网站的位置设置。可能仅允许一次、在使用期间允许、拒绝或仅给大致位置。一次获准不代表下次也获准。[Apple 定位设置][ios]、[Safari 网站设置][safari] |
| 微信、企业微信、QQ 或其他内置浏览器 | **兼容性待真机确认**；页面能打开、有 `navigator.geolocation`，都不足以确认能弹窗和返回有效读数。Android WebView 的宿主参与按来源授权。提示用系统浏览器打开正式网址；若需重新登录，回到本人班次重新操作，不在跳转链接里携带坐标或会话。微信另有 `wx.getLocation`，需评估 JS 接口安全域名、账号权限、服务端签名和位置字段；不能据此断言内置浏览器的标准 Web API 一定可用或不可用。[Android WebView][webview]、[微信 JS-SDK][wechat] |
| 无接口、非安全上下文或错误 `1` | 检测 `isSecureContext` 和 API 是否存在。`1 / PERMISSION_DENIED` 可能来自文档策略、系统或站点权限，不能一概提示「你拒绝了」。优先检查正式 HTTPS、页面策略和权限层级；用户可以直接改用获准方式或申请复核，无需反复弹窗。[W3C][geo]、[MDN 错误码][errors] |
| 错误 `2`、`3`，或读数不够精确 | `2 / POSITION_UNAVAILABLE` 表示取位失败，`3 / TIMEOUT` 表示取位超时，均不能证明不在场。区分「尚未取得位置」与「已取得但精度不足」，允许在前台手动重试或复核。网络中断、会话过期、班次已结束分别提示；提交后响应丢失，应先刷新本人考勤结果。[MDN 错误码][errors]、[仓库签到入口](../server/app.py) |

**其他选型。** 仅做圆形范围判断不需要绘图或逆地理编码；标准 Web 方案也契合当前 `script-src 'self'`、`connect-src 'self'`。如果试点表明某宿主是主要入口且标准定位不能满足需求，再比较专有 SDK 与独立原生客户端的覆盖、额外授权、第三方数据流和长期维护成本。引入地图或 App 本身不能保证室内定位到房间。浏览器也可能使用系统或厂商定位服务；例如 [Chrome 官方说明][chrome] 描述了 Google Location Services，不能承诺手机端定位完全离线。

## 服务端怎么判，误签与误拒如何取舍

1. **先给班次指定可验证的地点。** 候选配置是地点标识、WGS84 中心、半径（米）、适用班次及生效版本；不从班次地点的自由文本猜坐标。围栏中心记录来源、坐标系和现场校验结果。Web 规范用 WGS84；中国大陆高德底图/拾取器是 GCJ-02，百度坐标是 BD-09，不能直接与 WGS84 相减。第一版可直接使用经独立核对的 WGS84 场地点，免去传送成员坐标给地图服务；以后接入其他来源时明确转换方向、经纬顺序和已知点对照。坐标系不明的站点不开启自动判定。[W3C][geo]、[高德官方坐标说明][amap]
2. **只接收读数，裁决在服务端。** 可给原 POST 增加可选 JSON，定位分支提交具名字段 `latitude`、`longitude`、`accuracy`、`timestamp`；旧无请求体仅在实际策略允许时沿用。用户取自会话，地点和适用规则从当前班次获取。检查有限数、经纬范围、精度有效性、过旧及明显在未来的时间，不采用客户端的「距离合格」标志。缺失地点或无效配置不能转为定位通过。服务端用统一坐标系计算米制地表距离（例如 Haversine），不把经纬度的度数当米。[W3C 字段定义][geo]、[原接口](../server/app.py)
3. **分开两种时间。** [行政考勤时钟](../server/system_clock.py) 可模拟日期/时间；仍由它决定签到窗口、`checked_at` 和考勤状态。取位新鲜度用服务器**真实时钟**对照客户端采样时间，容忍的设备偏差需实测。若需限制同一请求重复使用，可由服务器在取位前签发绑定会话、班次及策略版本的短时一次性凭据（nonce）；签发/到期也用真实时钟，在共享存储中与成功签到原子消费。重复或并发请求只产生一次有效写入；结果不明先查已签到状态。此凭据约束请求有效期，不能验证设备位置真实。[仓库事务](../server/schedule_store.py)、[W3C 对位置来源的限定][geo]
4. **把边界读数单列为「无法确认」。** 对圆形围栏，设 `d` 为报告点到中心的距离，`R` 为围栏半径，`a` 为报告的精度半径，单位均为米。一个偏保守、可试验的判法：先检查点是否新鲜、精度是否满足试点质量上限；再用 `d + a ≤ R` 表示报告误差圆完全在内，`d − a > R` 表示完全在外，其余为与边界相交。相交、精度过差均不自动签到，给出重试/复核；完全在外仅说明这次读数不符合规则。只看 `d ≤ R` 会放过一部分外侧读数；用两圆只要相交就放行会使低精度读数更容易通过。保守规则会误拒真实在场的人，尤其在室内或邻楼边界。`a` 是估计值，不是误差硬上界；不能从公式推出本人在场的概率或区分不同楼层。[W3C 对 accuracy 和来源的定义][geo]、[Apple 对定位来源的说明][iosloc]

## 隐私与复核

与账号、班次和时间关联的读数可以识别个人；积累多个班次可能揭示行踪轨迹。《个人信息保护法》第 28 条列举行踪轨迹为敏感个人信息。上线前应由运营主体确认第 13 条处理依据、定位是否确有必要及适用的敏感信息规则；不能假定校园成员属于劳动关系，也不能拿系统权限弹窗代替业务告知或所需同意。按敏感个人信息处理时须有特定目的、充分必要性、严格保护措施，按第 29、30 条等落实相应单独同意和特别告知；基于同意的提供便捷撤回。按第 55、56 条事前进行影响评估，评估报告和处理情况记录至少保存三年；这不是原始坐标的保留期。[《个人信息保护法》第 6、13–19、28–30、55–56 条][pipl]

建议在按钮附近说清谁负责、为何本班要取位、送哪些字段、如何判定、保存多久、谁能看以及如何撤回、联系和申诉。仅在本次请求内使用原始经纬度，用后丢弃，不进 URL、浏览器持久存储、代理/应用日志、异常上报、数据库备份或导出。若申诉确需保留判据，优先保留签到方式、站点/规则版本、结果类别；这些绑定班次后也属于个人信息，应单列权限、最短期限及清理办法。失败原因用于汇总时用类别或区间，不积累每人每次的地理足迹。拒绝授权、无合适设备或技术失败可走已获准的非定位方式或人工复核；定位失败本身不直接写「旷班」。[W3C 隐私考虑][geo]、[个人信息保护法第 17、19、24、44–47、51 条][pipl]、[原人工改判](../server/overview.py)

## 渐进实施与验收

| 阶段 | 通过标准（拟议） |
| --- | --- |
| 1. 决定是否需要 | 考勤负责人界定要区分的是校区、楼宇还是房间；标注班次、现场认可范围、备用方式及跨地点连签规则，明确更不能接受哪类错误。确认处理依据、最少字段、复核责任人和期限。若要求区分同楼不同层，不能直接选择二维围栏作为唯一凭据。 |
| 2. 测试环境联调 | 对比代理后的已登录成员页、匿名 `/`、管理页的最终策略；只在成员点击时请求权限。覆盖 IP 与定位组合的各个分支，包括空 `exclude`、损坏或缺失设置；旧无请求体、无 `duty`、非本人排班、时间窗两端、跨日、模拟时钟、已有签到、连班、重复请求及写入失败回滚均有明确结果。原外勤和人工改判不受影响。 |
| 3. 自愿现场试点，先不影响考勤 | 在核实过的场内、边界、邻楼和明确场外点分别采样；覆盖室内/室外、Wi-Fi/蜂窝、Android Chrome、iOS Safari，以及成员实际使用的内置浏览器版本。对照首次/仅本次授权、拒绝、大致位置、关闭定位、锁屏切回、超时和弱网。以现场观察作独立参照，仅保留所需汇总：分别报告场外自动通过数/场外尝试数、场内未自动通过数/场内尝试数，并拆出拒绝、取位失败、边界不确定和耗时分布。样本不足的设备、宿主和地点标为未验证。 |
| 4. 按班次启用、可撤回 | 业务负责人依据试点数据确认各地点半径、可接受精度/读数时效、可容忍误签/误拒及复核能力后，再选范围启用；不预设全校统一数值。复测响应丢失后刷新、管理改判、同班列表/历史/备份/日志无原始坐标和到期清理。关掉定位策略后，已出勤记录仍可查，成员能按事先说明的原方式或复核完成考勤。 |

[geo]: https://www.w3.org/TR/2026/CRD-geolocation-20261118/
[getpos]: https://developer.mozilla.org/en-US/docs/Web/API/Geolocation/getCurrentPosition
[policy]: https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Permissions-Policy/geolocation
[errors]: https://developer.mozilla.org/en-US/docs/Web/API/GeolocationPositionError
[android11]: https://developer.android.com/about/versions/11/privacy/location
[android12]: https://developer.android.com/develop/sensors-and-location/location/permissions/runtime
[webview]: https://developer.android.com/reference/android/webkit/WebChromeClient#onGeolocationPermissionsShowPrompt(java.lang.String,%20android.webkit.GeolocationPermissions.Callback)
[chrome]: https://support.google.com/chrome/answer/142065?co=GENIE.Platform%3DAndroid&hl=en
[ios]: https://support.apple.com/zh-cn/guide/personal-safety/ips9bf20ad2f/web
[safari]: https://support.apple.com/zh-cn/guide/iphone/iphb01fc3c85/ios
[iosloc]: https://support.apple.com/zh-cn/102515
[wechat]: https://developers.weixin.qq.com/doc/subscription/guide/h5/jssdk.html
[amap]: https://lbs.amap.com/api/javascript-api-v2/guide/transform/convertfrom
[pipl]: https://www.cac.gov.cn/2021-08/20/c_1631050028355286.htm
