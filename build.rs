//! 只干一件事:没有 `web/dist` 时先把它建出来。
//!
//! `src/ui.rs` 里的 `include_dir!` 在展开时就要看到那个目录,而一个没跑过 `pnpm build` 的检出 ——
//! 以及只编后端的 CI —— 本来就没有它。这时候内嵌进去的是个空目录,`/ui/` 于是回答「这个二进制
//! 里没有管理页面」,而不是编译失败。前端产物变了要重编二进制,所以目录本身也报成输入。

fn main() {
    println!("cargo::rerun-if-changed=web/dist");
    if let Err(error) = std::fs::create_dir_all("web/dist") {
        // 建不出来(只读检出之类)也不拦:那时候目录本来就在,或者构建者另有安排。
        eprintln!("cargo:warning=web/dist 建不出来: {error}");
    }
}
