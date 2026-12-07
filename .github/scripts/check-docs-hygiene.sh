#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(cd "$script_dir/../.." && pwd)

while (($#)); do
  case "$1" in
    --root)
      [[ $# -ge 2 ]] || { echo 'usage: check-docs-hygiene.sh [--root <dir>]' >&2; exit 2; }
      root=$(cd "$2" && pwd)
      shift 2
      ;;
    *)
      printf 'unknown argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

ruby - "$root" <<'RUBY'
require 'pathname'

root = Pathname.new(ARGV.fetch(0)).realpath

candidates = []
%w[AGENTS.md README.md docs/contracts.md rust_hft/alpha-harness/README.md].each do |rel|
  path = root.join(rel)
  candidates << path if path.file?
end
%w[docs/architecture/*.md docs/agents/*.md .agents/skills/*/SKILL.md].each do |pattern|
  Dir.glob(root.join(pattern).to_s).sort.each do |match|
    path = Pathname.new(match)
    candidates << path if path.file?
  end
end
candidates.uniq!

if candidates.empty?
  warn "docs hygiene failed: no active docs found under #{root}"
  exit 1
end

stale_rules = [
  [
    /\btract\b.*\b(?:remains?|still)\b|\b(?:remains?|still)\b.*\btract\b|\btract\s+compatibility\b/i,
    nil,
    'stale claim: Tract was retired in #1451 and is no longer an active loader or compatibility runtime'
  ],
  [
    /\bonnx\b.*\b(?:remains?|still)\b.*\b(?:compatibility|loader|runtime)\b|\b(?:read-only|active)\s+onnx\s+compatibility\s+loader\b/i,
    nil,
    'stale claim: ONNX runtime/compatibility loading was retired in #1451'
  ],
  [
    /(?:ploy-ci\.yml|ci\.yml).*\b(?:bans?|forbids?|rejects?|prohibits?)\b.*(?:\.py\b|\bpython\b|\btch\b)|\b(?:bans?|forbids?|rejects?|prohibits?)\b.*(?:\.py\b|\bpython\b|\btch\b).*(?:ploy-ci\.yml|ci\.yml)/i,
    /\b(?:does\s+not|no\s+longer|removed|retired|used\s+to)\b/i,
    'stale claim: CI no longer bans Python/.py/tch (see ADR-0006)'
  ]
]

inline_link_re = /!?\[[^\]]*\]\(([^)]+)\)/
ref_link_re = /^\s*\[[^\]]+\]:\s*(\S+)/
scheme_re = /\A[a-zA-Z][a-zA-Z0-9+.-]*:/

errors = []

candidates.each do |file|
  rel = file.relative_path_from(root).to_s
  in_fence = false
  fence_char = nil
  fence_len = 0

  File.readlines(file, encoding: 'UTF-8').each_with_index do |line, idx|
    lineno = idx + 1
    stripped = line.lstrip

    if (m = stripped.match(/\A(`{3,}|~{3,})/))
      marker = m[1]
      if !in_fence
        in_fence = true
        fence_char = marker[0]
        fence_len = marker.length
        next
      elsif marker[0] == fence_char && marker.length >= fence_len && stripped.strip == marker
        in_fence = false
        fence_char = nil
        fence_len = 0
        next
      end
    end
    next if in_fence

    stale_rules.each do |pattern, allow_pattern, message|
      next unless line.match?(pattern)
      next if allow_pattern && line.match?(allow_pattern)

      errors << "#{rel}:#{lineno}: #{message}"
    end

    scan_line = line.gsub(/`[^`]*`/, '')
    targets = scan_line.scan(inline_link_re).map(&:first)
    if (rm = scan_line.match(ref_link_re))
      targets << rm[1]
    end

    targets.each do |raw|
      token = raw.strip.split(/\s+/, 2).first.to_s
      token = token[1..-2] if token.start_with?('<') && token.end_with?('>')
      next if token.empty? || token.start_with?('#') || token.match?(scheme_re)

      path_part = token.split('#', 2).first.to_s.split('?', 2).first.to_s
      next if path_part.empty?

      resolved = File.expand_path(path_part, file.dirname.to_s)
      unless File.exist?(resolved)
        errors << "#{rel}:#{lineno}: broken relative link -> #{token}"
      end
    end
  end
end

if errors.empty?
  puts "docs hygiene passed (#{candidates.length} files checked)"
  exit 0
end

errors.each { |err| warn err }
warn "docs hygiene failed with #{errors.length} issue(s)"
exit 1
RUBY
