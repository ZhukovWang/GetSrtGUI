#!/bin/bash

# 配置参数
CONCURRENCY=2  # 自动设置为 CPU 核心数，也可手动指定如 CONCURRENCY=4

check_deps() {
  local missing=()
  command -v mediainfo >/dev/null || missing+=("mediainfo")
  command -v jq >/dev/null || missing+=("jq")
  command -v mkvextract >/dev/null || missing+=("mkvtoolnix")
  command -v parallel >/dev/null || missing+=("parallel")

  if [ ${#missing[@]} -gt 0 ]; then
    echo "缺失依赖: ${missing[*]}"
    echo "安装命令:"
    [[ " ${missing[*]} " =~ "mediainfo" ]] && echo "  sudo apt install mediainfo"
    [[ " ${missing[*]} " =~ "jq" ]] && echo "  sudo apt install jq"
    [[ " ${missing[*]} " =~ "mkvtoolnix" ]] && echo "  sudo apt install mkvtoolnix"
    [[ " ${missing[*]} " =~ "parallel" ]] && echo "  sudo apt install parallel"
    exit 1
  fi
}

# 核心处理函数
extract_chs_sub() {

  local input_file="$1"
  local output_chs_file="${input_file%.*}.chs.srt"
  local output_en_file="${input_file%.*}.en.srt"

  # 步骤1: 生成 JSON 元数据
  json_data=$(mediainfo --Output=JSON "$input_file")
  
  # 步骤2: 解析 JSON 查找中文简体字幕轨道
  track_id_chs=$(echo "$json_data" | jq -r '
    .media.track[] |
    select(."@type" == "Text" and (.Language == "zh-Hans" or .Title == "Chinese Simplified")) # 筛选文本字幕轨道
    | .StreamOrder  # 输出轨道 ID
  ' | head -n1)

  # 步骤3: 导出字幕
  if [[ -n "$track_id_chs" && "$track_id_chs" != "null" ]]; then
    echo "find $input_file track id chs is $track_id_chs"
    mkvextract tracks "$input_file" "$track_id_chs:$output_chs_file"
    echo "字幕已导出: $output_chs_file"
  else
    echo "错误: 未找到中文简体字幕轨道: $track_id_chs"
    exit 1
  fi

  # 步骤3: 解析 JSON 查找英文字幕轨道
  track_id_en=$(echo "$json_data" | jq -r '
    .media.track[] |
    select(."@type" == "Text" and (.Language == "en" and .Forced == "No" and .Default == "No" and .Title != "SDH"))
    | .StreamOrder  # 输出轨道 ID
  ' | head -n1)

  # 步骤3: 导出字幕
  if [[ -n "$track_id_en" && "$track_id_en" != "null" ]]; then
    echo "find $input_file track id en is $track_id_en"
    mkvextract tracks "$input_file" "$track_id_en:$output_en_file"
    echo "字幕已导出: $output_en_file"
  else
    echo "错误: 未找到英文字幕轨道"
    exit 2
  fi

  cat "$output_en_file" >> "$output_chs_file"
  rm "$output_en_file"
}

# 导出函数供 parallel 调用
export -f extract_chs_sub

# 主程序
main() {
  check_deps
  shopt -s nullglob  # 处理无匹配文件的情况

  printf "%s\n" *.mkv | parallel --eta --progress --bar -j $CONCURRENCY extract_chs_sub

  shopt -u nullglob
}

# 执行入口
main "$@"