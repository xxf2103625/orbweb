# 配置指南

这一页讲怎么用:配置文件在哪、怎么改、改完怎么生效、每个字段管什么。字段的完整校验原文与
边界情形在 `docs/03-config-reference.md`,功能语义在 `docs/04-features.md`。

## 配置文件在哪

- 入口文件就是启动行 `-c` 给的那个,部署机上通常是 `/etc/orbweb/orbweb.yaml`。
- 入口里的 `include:` 列目录或文件,按写出的顺序合并;同名顶层键后面的覆盖前面的。
- 相对路径有两种基准。按**所在文件**解析:`include`、`root`/`alias`/`index`/`fallback`、
  `basic_auth.file`、`upstreams.*.ca_file`、`server.mime_types`,以及两张证书 ——
  `listen[].tls.cert`/`key` 与 `sites[].tls.cert`/`key`(2026-12-30 之前站点那一张漏了,按 CWD 解析,
  同一份配置里两种基准;现在两边同一条规则,见 WORKLOG 6.102)。
  按**进程当前目录**解析:日志与缓存目录、`pid_file`、`upgrade_sock`。拿不准就写绝对路径。
- 顶层只有五个键:`server`、`listen`、`upstreams`、`sites`、`limits`,外加 `include`。

## 怎么改

1. 改文件;或者在管理页「配置」里直接改并应用(应用前会先校验)。
2. 校验:`orbweb check -c <入口文件>`,一次列出全部错误与警告,不碰端口。
3. 生效:按下一节的标记决定是 reload 还是重启。

## 改了要不要重启

只有三种,下面字段表的最后一列就是这个标记。

| 标记 | 含义 | 怎么触发 |
| --- | --- | --- |
| 热加载 | 换表即生效,存量连接的下一个请求就看到新值 | `orbweb reload`、`SIGHUP`、管理页「应用」 |
| 正常重启 | 这项在结构指纹里,reload 会拒绝并点名是哪几项 | `systemctl restart orbweb`,或 Linux 上 `--upgrade` 交接 |
| 启动 | 承载它的服务对象只在启动时建立,reload 既不拒绝也不生效 | 同上,必须换新进程 |

## 值的写法

| 类型 | 写法 | 例子 |
| --- | --- | --- |
| 时长 | 数字加单位,单位 `ms`/`s`/`m`/`h`/`d` | `500ms`、`30s`、`10m`、`1h`、`7d` |
| 字节 | 数字加单位,单位 `k`/`m`/`g`(1024 进制) | `1024`、`64k`、`8m`、`1g` |
| 地址 | 数字 `IP:port`;管理口还可以写 `unix:/path` | `0.0.0.0:443`、`127.0.0.1:8080` |
| 布尔 | `true` / `false` | `daemon: false` |
| 列表 | YAML 序列,或同一项写多次 | `index: [index.html, index.htm]` |

`0` 与「不写」不等价的地方,字段表的默认列会写清楚。

## 最小可用配置

```yaml
listen:
  - id: web
    addr: "127.0.0.1:8080"

sites:
  - name: site
    server_names: [localhost]
    listen: [web]
    locations:
      - path: /
        return:
          status: 200
          body: "ok\n"
```

反代再加一段 `upstreams:` 并把 `location` 的 `return` 换成 `upstream: <名字>` 即可。

两份现成的实例:

- `conf/orbweb.yaml` + `conf/conf.d/`:可跑实例,后端指向 127.0.0.1 上的两个端口。
- `conf/full-example.yaml`:每个可配字段都出现一次,每行一句注释;`orbweb check -c conf/full-example.yaml`
  在仓库根目录跑通。下面「完整实例」就是它。

(下面两节由页面自己排:先是这份完整实例,再是按小节归并的字段表 —— 类型、默认、取值范围、
生效方式。左侧目录可以搜键名直接跳到那一行。)
