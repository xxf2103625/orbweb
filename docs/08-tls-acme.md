# 证书:SNI 选证与 ACME(M4,进行中)

本文范围:同端口多证书的逐连接选证、ACME 自动签发与续期、证书热替换。逐连接选证与 `GET /certs` 已实现(`src/tls.rs`),ACME 签发与续期尚未落地(`src/acme.rs` 还不存在),所以下面 ACME 各节仍是设计。

## 现状

每个带 `tls` 的 listener 由 `tls_listener()`(`main.rs`)建一次 `TlsSettings::with_callbacks(SniSelector)`,再把 `tls.cert/key` 那张证书装到同一个 acceptor 上当默认证书(`TlsSettings` deref 到 `SslAcceptor`,所以两个构造函数的能力可以合用)。握手时 `SniSelector::certificate_callback` 按 SNI 查 `CertStore`(精确名 → 通配名 → 查不到就用默认并计数),`GET /certs` 就是这张表的内容。`preflight()` 在 `check` 时按同样的路径加载证书,所以坏 key、证书与 key 不配对、证书已过期三种情况现在都能测出来。

| 能力 | 状态 | 落点 |
| --- | --- | --- |
| SNI 逐连接选证 | 已实现 | `src/tls.rs` 的 `CertStore` + `SniSelector`,`main.rs::tls_listener` |
| ACME 客户端与账户 | 未实现(M4) | 新增 `src/acme.rs`,后台服务 |
| challenge handler | 未实现(M4) | `proxy.rs::request_filter` 最前面 |
| 续期循环与退避 | 未实现(M4) | `src/acme.rs` |
| `GET /certs` | 已实现 | `admin.rs::list_certs`,输出 `sni_unmatched` 与每张证的 `not_after`/`seconds_left` |
| OCSP stapling | 未定 | 取决于 openssl 侧能力 |

## SNI 逐连接选证

pingora 提供 `TlsAccept` trait(`pingora-core/src/listeners/mod.rs`),`certificate_callback(&self, ssl: &mut TlsRef)` 在握手中被调用,实现者用 `SSL_use_certificate` / `SSL_use_private_key` 换证 —— **只有 openssl 与 boringssl 支持**,本项目 TLS 走 openssl,正好可用。

一个坑要先说清:pingora 0.9.1 里 `TlsSettings::intermediate(cert, key)` 把 `callbacks` 置为 `None`,而 `TlsSettings::with_callbacks(cb)` 建出的 acceptor 不带任何证书,两者没有 setter 可以合并。所以带 SNI 的 listener 必须走 `with_callbacks`,并由回调负责所有情况:

```text
握手开始
  ├─ ssl.servername(HOST_NAME) 取 SNI,规范化:小写、去尾点(与 SiteTable 的 Host 归一化同一函数)
  ├─ 精确命中仓库 → 装该证书
  ├─ 否则试通配 `*.example.com`(与站点 `server_names` 同一套匹配语义)
  ├─ 否则装默认证书(listener 自己 `tls.cert/key` 那张,或自签)并计数 +1
  └─ 仓库是 ArcSwap<BTreeMap<String, Arc<CertPair>>>,回调只 load 一次快照,不加锁
```

没有 SNI 的老客户端拿到默认证书,行为与现在一致。默认站点因此仍然有意义:它决定「证书发给了错的域名」时客户端看到哪个站点。

## 热替换

新证书写进 `ArcSwap` 的条目即完成替换:存量连接已经握完手,继续用旧证书直到关闭;新连接自然拿到新的。不重启、不断连,也不需要 `reload` —— `structural_parts` 指纹的是 `(&l.addr, &l.tls)`,即证书**路径**,续期写回同一路径不会触发「结构变更」拒绝。这也是把证书仓库做成进程内结构、而不是「改配置让 pingora 重建 acceptor」的原因:后者每次续期都要重建 listener 服务。

磁盘形态按 TODO.md:`certs/<domain>/fullchain.pem` + `privkey.pem`(0600),先写临时文件再 `rename`,保证读到的永远是完整文件。

## challenge 不能被站点规则拦住

`/.well-known/acme-challenge/<token>` 必须在 `request_filter` 里**先于限速、`basic_auth`、`access:`、location 匹配**命中内部 handler。理由与「限速排在认证之前」同源:CA 的探测请求不该被用户配置的 `limits.rate` 打成 429、被 `rewrite` 改走、被整站 `deny` 挡掉,否则签发失败的原因藏在别人的配置里,查起来极慢。HTTP-01 走 80 明文;TLS-ALPN-01 走 443,握手时要按 SNI 提供一张 `acme-tls/1` 的一次性自签证书 —— 正好复用上面那套 SNI 回调,不需要额外端口。

## 续期与失败退避

后台服务 `acme` 每分钟扫一次仓库:

- `not_after - now < 30d` 触发续签;`auto_tls: true` 的站点首次见到就发起签发(计划字段,`src/config.rs` 里还没有;显式配了 `listen.tls.cert/key` 时手动证书优先,不自动覆盖)。
- 失败指数退避 `1m → 2m → … → 6h` 封顶;连续 3 次失败 `log::error!` 一次(不是每次失败都刷日志),并把原因存进 `/certs` 的 `renew_error` 字段。
- 签发失败继续用旧证书,绝不因为「新证没拿到」把旧证从仓库里摘掉。
- 新站点首次签发期间:先用自签或只服务 HTTP,签发成功后下一次握手自然切过去。
- 账户密钥 `state/acme/account.key`(0600)持久化,注册与 ToS 接受只做一次;CA 端点可配,默认 Let's Encrypt 生产,可切 staging 避免踩速率限制。

## 依赖选型

`pingora-acme` 未发布,自己接一个库。库的职责边界要划清:**只负责 ACME 协议(RFC 8555)与 JWS**,challenge 的 HTTP handler、证书仓库、续期节奏都在 orbweb 侧,这样换库不动请求路径。

| 候选 | 结论 |
| --- | --- |
| `instant-acme 0.8.6` | 首选:纯 Rust、维护活跃、API 面小 |
| `acme-lib 0.9.1` | 退路:功能更全但抽象重 |
| `rustls-acme 0.15.4` | 不可用:绑定 rustls,而本项目 TLS 走 openssl(见 TODO.md 待决策) |

通配符证书需要 DNS-01,依赖 DNS provider 插件,列为后续;多实例共享同一账户需要外部锁,也列为后续。

## 验证方式

本地 pebble CA(与仓库同目录跑),脚本 `tmp/acme_check.sh`,覆盖「申请 → HTTP-01 验证 → 安装 → 续期 → 热替换」全链路:

- 站点配 `auto_tls: true`,断言 `openssl s_client -servername …` 拿到的证书 issuer 是 pebble,而不是默认证书。
- 同端口挂两个域名两张证,断言各自拿到自己的证书、无 SNI 拿到默认证书。
- 把 CA 时间推到续期窗口,断言续期后证书序列号变化,期间对同一域名的打流请求 0 失败(证明是热替换)。
- 给该站点配 `limits.rate: 1` 与一条 `rewrite`,断言 challenge 仍 200 —— 这条断言防的就是「用户配置挡住签发」的回归。
- CA 挂掉时断言旧证书继续服务,`/certs` 里 `renew_error` 非空且到期倒计时在减少。

真实域名的签发 + 自动续期是 M4 的退出标准(见 [11-roadmap.md](11-roadmap.md)),pebble 只证明协议与热替换正确,不证明速率限制处理正确。
