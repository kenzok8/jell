# luci-app-cloudreve (OpenWrt LuCI 25.12 Slim Edition)

面向 **OpenWrt 25.12** 全新重写的精简版 `luci-app-cloudreve`，完全移除 `luasrc` / `luci-compat` 依赖，采用原生客户端 JavaScript + `rpcd-mod-ucode` 架构，兼容 Cloudreve v4 与 v3。

## 设计理念：极简表单 + 路由器底层自动化保护

仅在 LuCI 后台保留**进入 Cloudreve Web 管理面板前必须在路由器侧设定的 9 项核心配置**（存储策略、用户、离线下载等均交由 Cloudreve 自身后台管理）：

- **启用 (`enabled`)** 与 **监听端口 (`port`)**：默认 `5212`，升级安装自动保留旧端口。
- **允许从 WAN 访问 (`open_firewall`)**：通过 `procd` 在 `fw4` 中动态注册 WAN 放行规则，停止服务自动清理，不污染 `/etc/config/firewall`。
- **启用 HTTPS (`enable_ssl`)**：勾选后展开证书与私钥路径。
- **数据目录 (`data_dir`)**：自动探测 `/mnt/*` 外置磁盘及剩余空间；启动脚本内置 30 秒外置磁盘挂载等待保护（未挂载自动中止启动，防止写爆闪存），且以**无损合并**方式更新 `conf.ini`，保留用户手动配置的 `[Database]`（MySQL/PostgreSQL）、`[Redis]`、`[Slave]`、`[CORS]` 等自定义段落与 `SessionSecret`。
- **临时目录 (`temp_dir`)**：默认使用 `/tmp/cloudreve/temp` 内存盘，避免分片上传磨损路由器闪存。
- **程序路径 (`bin_path`)**：支持小闪存路由器将主程序置于外置存储。
- **内存占用上限 (`gomemlimit`)**：可选限制 Go 堆内存，防止小内存路由器大文件传输触发 OOM。
- **日志级别 (`log_level`)** + **实时日志页 (`log.js`)**：后台自动写入 `/var/log/cloudreve.log` 并限制 1MB 原地轮转裁剪，支持按级别/关键字过滤、自动刷新、复制、下载与一键清空。
