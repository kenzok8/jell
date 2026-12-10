#!/bin/sh

# 配置路径
PASSFILE="/etc/openvpn/server/psw-file"
BANFILE="/etc/openvpn/server/banned-users"
LOG_FILE="/etc/openvpn/openvpn-password.log"
TIME_STAMP=$(date "+%Y-%m-%d %T")

# 1. 检查环境变量是否存在
if [ -z "$username" ] || [ -z "$password" ]; then
    echo "${TIME_STAMP}: [AUTH] 错误: 未接收到用户名或密码" >> ${LOG_FILE}
    exit 1
fi

# 1.1 禁止名单
if [ -f "$BANFILE" ] && awk -v u="$username" '!/^[[:space:]]*[#;]/ && $1==u {found=1} END{exit !found}' "$BANFILE"; then
    echo "${TIME_STAMP}: [AUTH] 禁止: 用户=$username" >> ${LOG_FILE}
    exit 1
fi

# 2. 从密码文件中提取该用户的正确密码 (第2列)
CORRECT_PASSWORD=$(awk -v u="$username" '!/^;/&&!/^#/&&$1==u{print $2;exit}' ${PASSFILE})

# 3. 比对密码
if [ -n "$CORRECT_PASSWORD" ] && [ "$password" = "$CORRECT_PASSWORD" ]; then
    echo "${TIME_STAMP}: [AUTH] 成功: 用户=$username" >> ${LOG_FILE}
    exit 0
fi

echo "${TIME_STAMP}: [AUTH] 失败: 用户=$username" >> ${LOG_FILE}
exit 1
