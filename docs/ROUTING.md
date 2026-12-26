# Gatel 路由匹配

原有的 `/*` 继续覆盖根路径和任意深度的子路径。`/api/*` 等价于 Salvo 模板
`/api/{**rest}`，包括 `/api` 和 `/api/`。只想匹配下一层时用 `/api/{name}`。
要判断磁盘上的类型，再加 `match file="exists"` 或 `match directory="exists"`。

## 路径语法

| 路由 | 可匹配 | 不匹配 |
| --- | --- | --- |
| `/api` | `/api` | `/api/`、`/api/x` |
| `/api/{name}` | `/api/x`、`/api/x/`、`/api/x.txt` | `/api`、`/api/x/y` |
| `/api/{*?name}` | `/api`、`/api/x` | `/api/x/y` |
| `/api/{*+rest}` | `/api/x`、`/api/x/y` | `/api`、`/api/` |
| `/api/{**rest}`、`/api/{*rest}`、`/api/*` | `/api`、`/api/`、`/api/x/y` | `/apix` |
| `/api*` | `/api`、`/apix`、`/api/x` | `/ap` |
| `/img/{name}.css` | `/img/main.css` | `/img/a/main.css`、`/img/main.js` |
| `/u/{id:num}` | `/u/42` | `/u/x` |
| `/u/{id:num[3]}` | `/u/042` | `/u/42` |
| `/color/{value:hex}` | `/color/FF01` | `/color/XYZ` |
| `/blog/{slug\|[a-z]+}` | `/blog/hello` | `/blog/2026` |

模板交给 Salvo 的 `PathFilter` 解析，支持混合段、宽度约束和正则。
正则中的反斜杠要遵守 KDL 字符串转义规则。通配参数放在末尾，参数名不可重复。
模板上限为 128 段。插件可以通过 `req.param::<String>("id")` 读取原生参数。
旧配置里的字面花括号请在精确路径中写成 `%7B`、`%7D`，字面星号写成 `%2A`。模板中用双花括号表示字面花括号，例如 `/{{literal}}/{id}`。

路由匹配忽略查询字符串。Gatel 保留精确路径的尾斜杠区别，模板遵循 Salvo 的分段语义。
Gatel 在访问控制前解码一次，规范化点段和分隔符。`/api%2F42` 按 `/api/42` 选路，
`/api/%252F` 的单段参数值为字面量 `%2F`。转发的原始 URI 保持原有转义。

## 单层文件、目录和子孙文件

```kdl
site "*" {
    route "/assets/{entry}" {
        match file="exists"
        file-server root="www"
    }
    route "/assets/{entry}" {
        match directory="exists" root="www"
        respond "directory"
    }
    route "/assets/{*+path}" {
        match file="exists"
        file-server root="www"
    }
    route "/*" { respond status=404 "not found" }
}
```

完整配置见 [native-routes.kdl](../examples/native-routes.kdl)。在配置文件旁创建
`www/assets/LICENSE` 和 `www/assets/v1.0/index.html`，再启动服务。
访问 `/assets/LICENSE` 会返回无扩展名的文件。访问 `/assets/v1.0` 或
`/assets/v1.0/` 会命中目录。访问 `/assets/v1.0/index.html` 会命中子孙文件。
只要单层时，删除第三条路由。要匹配任意层级的目录，将目录路由改为
`/assets/{*+path}`。要包括 `/assets` 本身，用 `/assets/{**path}`。

- 相对根目录以配置根目录为基准。检查使用完整 URL 路径，保留 `/assets` 前缀。
  同一路由直接配置了 `file-server root=...` 时可以省略条件上的 `root`。
  代理或直接响应需要在 `match` 中指定根目录。每条路由最多使用一个类型条件。
- 检查发生在中间件、重写、目录索引和 SPA 回退之前。缺失、隐藏或解析后越界的目标
  不命中，继续尝试下一条路由。规则与文件服务器共用公开文件名和路径检查。
  文件系统可能在检查后变化，请在最终处理器继续执行权限和路径检查。
- 文件条件按候选路由异步提交到有并发上限的文件工作池，等待许可超过 100 ms
  将返回 503。文件服务器会再次检查实际目标。纯 URL 路由不探测磁盘。
  只需要正常的文件、索引和 404 时，直接用 `file-server` 可省去额外探测。

## 重叠路由

先选站点，再按精确路径、最长静态前缀、各段的具体程度排序。前缀相同的模板从左到右
比较，固定段优先于约束段，然后依次是普通参数、零或一段、非空尾部、任意尾部。
已完整匹配的模板优先于额外接受空尾部的模板。接下来比较是否限定方法、附加条件数量、
`priority` 数值，数值大的优先。GET 同时接收 HEAD。

同一形状的普通参数仅改名，或把 `/api/*` 改写为 `/api/{**rest}` 后重复声明，
若其他条件一致会报错。对无法证明互斥的同级约束（例如两个正则），请使用不同的
`priority` 明确先后。配置顺序不影响结果。

[性能测试和复现方法](../benchmarks/native-routing.md)
