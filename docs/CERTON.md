# certon 0.7 集成边界

本项目升级至 `certon 0.7.0`，保留 `default-features = false` 与 `ring`。
以下决策根据该版本发布源码及本地集成测试，不将库具备的功能等同于 Gatel 已开放的功能。

## 哪些统一，哪些分层

| 概念 | 当前处理 | 原因 |
|---|---|---|
| `CertStore` / `CertificateResource` | 直接采用 certon 契约，生产签发、缓存恢复使用 `AtomicCertStore` | 不再自创证书持久化接口；证书、私钥、issuer 元数据完整往返 |
| 旧 `Config` → `Policy` / `CertManager` | 暂不取代 Gatel 的声明配置和运行管理器 | `Policy` 是签发策略；Gatel 配置还决定资源身份、命名空间和 generation 发布。固定提前续期时长也不等同于有效期比例 |
| 账户 `Storage` | 保留受限适配器 | certon 0.7 提供账户快照，Gatel 负责私有文件、注册 intent 和 OS 文件锁 |
| 活动 `CertificateStore` 与 certon `CertCache` | 保留 Gatel 运行时 store | ResourceId、失效签发令牌、reload 原子发布与域名缓存不是同一契约 |

`AtomicCertStore` 已公开并实现 `certon::CertStore`，测试也将它注入真正的
`certon::CertManager` 后加载证书。生产续期仍由 Gatel 管理生命周期和发布权限，
不是同时启动两个自动续期管理器。当前没有配置化远程 store 工厂。

## 持久化与迁移

- 账户快照绑定完整 CA 地址和配置邮箱。Gatel 将快照和迁移回执分别保存为私有的 `account-v2-<hash>.key` 文件。
- 升级前停止旧版本并备份账户目录。首次签发或续期时，Gatel 仅从同一账户目录读取 0.3 的原子记录，核对 `registration-intent.key` 后调用 certon 的 `migrate_account_ca_identity`。缺少注册 URI、注册密钥缺失或不一致时停止迁移。旧记录保留为只读，迁移回执防止已删除的账户重新生效。
- 证书记录沿用原有 issuer 字段。账户目录已按完整 CA 地址和邮箱隔离，升级后可直接复用已有证书。
- 每个后端限定一个账户命名空间和 issuer；写入者仍须由宿主协调。
- 新证书写为 `certificate-<hash>.identity`：有版本的 JSON 单记录，包含资源元数据及显式 PEM 字段。不能直接序列化 `CertificateResource` 代替，因为它跳过 PEM 字段。
- 完整记录不超过 256 KiB。写入前验证证书/私钥和声明名称覆盖，使用同目录私有临时文件、sync、rename；Unix 同步父目录。Windows 权限继承目录 ACL，不承诺任意文件系统断电持久性。
- 新记录缺失时，可只读加载同一命名空间的旧 `<host>.identity`，再回退 `.crt`/`.key`。新记录损坏明确返回错误，不回退旧材料。更早基础目录的无账户归属缓存不自动导入。
- 删除写入 tombstone，阻止旧缓存复活；保留旧文件用于人工恢复，因此不是私钥安全擦除。删除不存在的目录中的资源成功且不创建目录。
- 名称键遵循该版本 `names_key()` 实现，但拒绝排序后逗号拼接超过 1024 字节的 SAN 集合：该版本会截断而非散列完整集合，不同集合可能形成同一个键。写入和读取均拒绝这种有损键；恰好 1024 字节仍可正常保存。当前支持具体 DNS/IP 名称，不开放通配符管理。名称校验使用 rustls SAN 校验；certon 的 `names` 还包含 CN，不能与 SAN 列表直接比较。
- trait 是异步接口，但本地后端仍执行有界同步文件 I/O；没有宣称非阻塞文件后端、跨主机一致性或恶意父目录防护。

## 生命周期与后续方向

证书发布暂存中被替换、移除或因并发续期而未采用的材料，在宿主的
`finish_publication` 阶段释放，不再由当前 runtime 持有到下一次退休。
该阶段在 generation 锁及所有发布 guard 释放后执行；现有 TLS 读者仍通过独立
Arc 保有自己的 certified key。释放多余引用不等于保证底层密码实现或分配器完成安全擦除。
后续 generation 可以在旧 finish 尚未结束时提交；清理只取走本次发布记录中的退休材料，
不能根据当前证书表重新挑选删除对象。状态与证书的逆序 finish 已有弱引用回归测试。

ACME worker 只持有独立续期状态，不反向持有管理器，避免管理器与 worker 的强引用环。
最后一个管理器释放会取消 worker；确定性等待和存储排空仍需显式 `shutdown()`。

后续开放 ARI、OCSP、DNS-01 或受控 On-Demand 时，再选择对应 `Policy` 字段作为
规范化值，逐项验证配置语义。若采用完整 `CertManager` 执行签发，必须先接入
Gatel 的取消、账户协调、候选证书验证和 generation 发布边界，不能直接让库缓存
绕过宿主发布。账户锁覆盖完整的签发流程，certon 内层锁的释放不会提前结束这个流程。

当前测试使用本地协议 CA 与自签 fixture；真实外部 CA staging、macOS、断电恢复
和远端 CI 仍需单独验收。

## 私钥目录访问边界与部署验证

`certon` 的 `FileStorage` 与 Gatel 的 `AtomicCertStore` 在 Unix 上以 `0700` 创建账户目录、以 `0600` 创建临时文件与私钥记录，并在加载私钥时强制校验 `mode & 0o077 == 0`；在 Windows 上 NTFS ACL 无法映射为 POSIX mode，`certon` 与 Gatel 均依赖部署方在父目录配置的继承 DACL。上线前与续期/轮换验收时，须按以下四步验证 ACME 存储目录（含 `certificate-<hash>.identity`、`account-v2-<hash>.key`、`registration-intent.key`、`account.lock` 及 `.gatel-identity-<pid>-<seq>.tmp`）和手动 TLS 私钥 / `file:` Secret 目录：

1. **服务账户与根目录准备**：
   - **Windows**：以专用服务账户运行 Gatel，在写入任何密钥或启动进程前先重置已有目录树上的旧显式 ACE，再移除根目录继承权限，仅授予服务账户、`SYSTEM` 与 `Administrators` 对象及容器继承完全控制 `(OI)(CI)F`，并显式移除 `BUILTIN\Users`、`Authenticated Users` 与 `Everyone`：
     ```powershell
     icacls "C:\ProgramData\gatel\acme" /reset /t
     icacls "C:\ProgramData\gatel\acme" /inheritance:r /grant:r `
       "NT SERVICE\gatel:(OI)(CI)F" "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" `
       /remove "*S-1-5-32-545" "*S-1-5-11" "*S-1-1-0"
     ```
   - **Unix**：使用专用非特权服务账户创建 `0700` 目录，并在 systemd 单元与外部密钥下发任务中设置 `UMask=0077` / `umask 077`：
     ```sh
     install -d -m 0700 -o gatel -g gatel /var/lib/gatel/acme
     ```
2. **子目录继承验证**：
   - Gatel 初始化 `accounts-v1/<hash>/` 子目录后，在 Windows 上执行 `icacls "C:\ProgramData\gatel\acme\accounts-v1"` 核对新建子目录均继承 `(I)(OI)(CI)(F)` 且不含 `BUILTIN\Users`、`Authenticated Users`、`Everyone`；在 Unix 上核对子目录权限为 `0700`（若已有目录满足 `mode & 0o077 != 0`，`Issuer::new` 将直接拒绝启动）。
3. **临时暂存文件（`.tmp`）与原子替换边界**：
   - ACME 证书落盘与续期先在同目录创建 `.gatel-identity-<pid>-<seq>.tmp`（`account-v2-<hash>.key` 与 `registration-intent.key` 也由 `certon::FileStorage` 在同目录写临时文件），`sync_all` 后原子 `rename` 覆盖目标文件；外部工具轮换手动 TLS 私钥或 `file:` Secret 时同样应写 `.tmp` 后 `mv` / `MoveFileEx`。
   - **Windows 注意事项**：同卷 `MoveFileEx` / `rename` 会**保留 `.tmp` 创建时从其所在暂存目录继承的 DACL**，不会自动改用目标路径旧文件的 ACL。仅收紧单个 `.key` 文件、或在 `%TEMP%` 等含 `BUILTIN\Users` 读取权限的目录生成 `.tmp` 再移动到密钥目录，都会导致轮换后的新私钥暴露给本机其他账户。必须锁紧父目录 `(OI)(CI)` 继承并在同一受限目录内暂存 `.tmp`。
   - **Unix 注意事项**：Gatel 以 `0600` 创建 `.gatel-identity-*.tmp`；外部轮换工具在 `mv` 前必须以 `0600`（`umask 077` 或 `install -m 0600`）创建 `.tmp`，否则暂存窗口可能泄露私钥，且 `rename` 替换 inode 后会被 Gatel 的 `check_permissions`（要求 `mode & 0o077 == 0`）拒绝重载。
4. **续期 / 轮换后的双账户验证**：
   - 原子轮换生成的是全新文件/inode，初次部署及触发一次证书续期或密钥轮换后，须分别用两个账户做正反向验证：
   - **服务账户验证（应成功）**：确认服务账户可正常创建、读取和热重载初始与轮换后的 `certificate-<hash>.identity`、`account-v2-<hash>.key`、`registration-intent.key`、手动 `.key` 及 `file:` Secret。
   - **无关普通本地账户验证（应拒绝访问）**：切换到不属于服务账户组且非管理员/非 `root` 的普通本地账户，验证列举目录、读取初始私钥、读取暂存 `.gatel-identity-*.tmp` 以及读取**轮换后新生成的 `.identity` / `.key` 文件**均返回 `Access is denied` / `Permission denied`。自动化回归见 `crates/gatel-tls/src/acme/access_boundary_tests.rs`。
