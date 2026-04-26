#!/usr/bin/env fish
# claw 启动脚本 — 设置环境变量后编译运行
# 用法: fish run.fish [prompt...]
# 示例: fish run.fish "帮我写个 hello world"

set -x ANTHROPIC_AUTH_TOKEN   "sk-2b8ead5c888946d28b5af268deebea14"
set -x ANTHROPIC_BASE_URL     "https://api.deepseek.com/anthropic"
# set -x ANTHROPIC_API_KEY    "sk-ant-api03-xxx"  # 如果不用 token，用 api key

# 可选: OpenAI 兼容
# set -x OPENAI_API_KEY       "sk-xxx"
# set -x OPENAI_BASE_URL      "https://api.openai.com/v1"

cd (dirname (status -f))/rust

# 首次运行先编译 release 版（后续跳过）
and cargo build 2>&1 | tail -1

# 运行
and ./target/debug/claw $argv
