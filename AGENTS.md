# 公共规则(用户口径)

在这个仓库里工作的 agent 都要遵守的约定。逐条标出来源,能核实的才写在这里。

## 1. 验证不走 GitHub CI

改动不靠 push 触发 GitHub Actions 来验证。`.github/workflows/ci.yml` 是既有的(两格:`web` 与 `rust`),但**它不是验收口径**:验证要在本地或真机上跑项目自己的检查(`cargo fmt --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --locked --all-features`、`tmp/` 那十几套端到端脚本、`cd web && pnpm test && pnpm lint && pnpm build`)。

本轮口头重申;更早的原话在会话归档里没检索到。

## 2. 共享工作区的提交方式

多个 agent 共用同一个工作区时,提交必须选择性进行:用 eval 的 `commit` 命名空间(`commit.draft()` → `only`/`take`/`drop` → `commit`),只提自己写的行。**禁止** `git add`、`git commit -a`、`git stash`、`git checkout -- <path>`、`git restore` —— 它们会把别人未提交的行一起带走。

## 3. 别人正在改的文件不要碰

另一个 agent 正在修改的文件(以文件 mtime 或对方的声明为准)既不要编辑,也不要替它提交。宁可让工作区留着未提交的改动,也不要把别人验到一半的状态提掉。

## 4. 提交不要拖

分析清楚了就写好提交说明直接提交,不要把「提交」这件事攒成一轮再问。提交说明写清改了什么、为什么、验证跑了什么、哪些没跑。

## 5. 回复语言与口径

中文回复。事实优先,不夸大;没跑过的结论要标出来(推断就写推断),报出的数字要来自实际输出。

## 6. 性能对比的线程口径

nginx 与 orbweb 做性能对比时**按监听口对齐线程**,统一每口 8 个:nginx 侧 `worker_processes 8`;orbweb 的 `server.threads` 是全部监听口的预算(`Config::worker_shares` 按口分),所以三口夹具写 `threads: 24`、单口夹具写 `8`。按进程总数对齐会让被测端口只拿到 1/N 的算力,那是夹具的锅。

不同压测器的数字不同口径,不能互相对撞:`ab`/`hey` 是 HTTP/1.1 生成器,`h2load` 才能打 h2;要比较 h2 与 h1 就用同一个生成器(`h2load` 与 `h2load --h1`)打同一批端口。

## 7. tmp/ 的入库约定

`.gitignore` 用 `/tmp/*` 忽略整个 `tmp/`,再靠 `!tmp/…` 白名单把要随仓库分发的夹具逐个放出来:端到端与基准脚本本身、它们调用的桩件(`echo.py`、`ws_client.py` 这类)与留作回归的探针。所以:

- `tmp/` 里的日志、生成的夹具、配置副本默认不入库,这是设计而不是遗漏。
- 新写一套要给别人跑的夹具脚本,**必须同时加 `!tmp/…` 白名单**,否则它永远不会被跟踪。
- 反过来,别把临时产物加进白名单。

## 8. 开发阶段的所有隐私信息不要提交到公共仓库
