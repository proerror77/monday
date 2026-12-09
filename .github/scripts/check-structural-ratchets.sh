#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(cd "$script_dir/../.." && pwd)

while (($#)); do
  case "$1" in
    --root)
      [[ $# -ge 2 ]] || { echo 'usage: check-structural-ratchets.sh [--root <dir>]' >&2; exit 2; }
      root=$(cd "$2" && pwd)
      shift 2
      ;;
    *)
      printf 'unknown argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

ruby -I "$script_dir/vendor/tomlrb/lib" -rjson -rpathname -rtomlrb - "$root" <<'RUBY'
root = Pathname.new(ARGV.fetch(0)).realpath
rust_root = root.join('rust_hft')

# 1. Verify wall-clock ban configuration in rust_hft/clippy.toml.
clippy_path = rust_root.join('clippy.toml')
abort "missing wall-clock ban config: #{clippy_path}" unless clippy_path.file?
clippy_cfg = Tomlrb.parse(File.read(clippy_path))
disallowed = (clippy_cfg['disallowed-methods'] || []).map { |entry| entry.is_a?(Hash) ? entry['path'] : entry }
%w[std::time::SystemTime::now chrono::Utc::now chrono::Local::now].each do |required|
  abort "rust_hft/clippy.toml missing disallowed method: #{required}" unless disallowed.include?(required)
end

# 2. Map workspace member directories to workspace IDs.
registry = JSON.parse(File.read(rust_root.join('workspaces.json')))
member_owners = []
registry.fetch('workspaces').each do |entry|
  ws_id = entry.fetch('id')

  manifest_path = rust_root.join(entry.fetch('manifest'))
  data = Tomlrb.parse(File.read(manifest_path))
  data.fetch('workspace').fetch('members').each do |member|
    dir = Pathname.new(File.expand_path(member, manifest_path.dirname.to_s)).realpath
    member_owners << [dir.to_s, ws_id]
  end
end
member_owners.sort_by! { |dir, _| -dir.length }

banner_re = /^\s*\/\/\s*([=-])\1{3,}/
commented_use_re = /^\s*\/\/\s*(?:pub(?:\([^)]*\))?\s+)?use\s+[A-Za-z_][A-Za-z0-9_:]*(?:::\{[^}]*\}|::\*|::[A-Za-z0-9_]+)?(?:\s+as\s+[A-Za-z0-9_]+)?\s*;/
too_many_args_re = /#\[allow\(clippy::too_many_arguments\)\]/

zero_tma_files = %w[
  rust_hft/market-core/ports/src/events.rs
  rust_hft/research-core/manifest/src/lib.rs
  rust_hft/shared/model-runtime/src/model.rs
  rust_hft/market-core/engine/src/execution_worker/mod.rs
  rust_hft/market-core/engine/src/execution_worker/admission.rs
  rust_hft/market-core/engine/src/execution_worker/builder.rs
  rust_hft/market-core/engine/src/execution_worker/control.rs
  rust_hft/market-core/engine/src/execution_worker/reconcile.rs
  rust_hft/market-core/engine/src/execution_worker/streams.rs
  rust_hft/market-core/engine/src/execution_worker/submission.rs
  rust_hft/market-core/engine/src/execution_worker/types.rs
  rust_hft/market-core/runtime/src/system_builder/simulated_execution.rs
  rust_hft/execution-gateway/adapters/adapter-polymarket/src/lib.rs
  rust_hft/apps/backtest/src/config.rs
  rust_hft/tools/collector/src/archive_io.rs
  rust_hft/tools/collector/src/polymarket_raw.rs
].each_with_object({}) { |rel, h| h[rel] = true }

workspace_ceilings = {
  'core' => 0
}
workspace_counts = Hash.new(0)

errors = []
files_checked = 0

Dir.glob(rust_root.join('**/*.rs').to_s).sort.each do |abs|
  path = Pathname.new(abs)
  rel = path.relative_path_from(root).to_s
  parts = rel.split('/')
  next if parts.include?('target') || parts.include?('patches') || parts.include?('native')

  files_checked += 1
  owner = member_owners.find { |dir, _| abs.start_with?("#{dir}/") }&.last

  File.readlines(path, encoding: 'UTF-8', invalid: :replace).each_with_index do |line, idx|
    lineno = idx + 1
    if line.match?(banner_re)
      errors << "#{rel}:#{lineno}: forbidden comment banner (`// ====` or `// ----`)"
    end
    if line.match?(commented_use_re)
      errors << "#{rel}:#{lineno}: forbidden commented-out `use` statement"
    end
    if line.match?(too_many_args_re)
      workspace_counts[owner || 'unowned'] += 1
      if zero_tma_files[rel]
        errors << "#{rel}:#{lineno}: #[allow(clippy::too_many_arguments)] is forbidden in refactored file"
      end
    end
  end
end

workspace_ceilings.each do |ws_id, ceiling|
  actual = workspace_counts[ws_id]
  if actual > ceiling
    errors << "workspace #{ws_id}: #[allow(clippy::too_many_arguments)] count #{actual} exceeds ceiling #{ceiling}"
  end
end

if workspace_counts['unowned'] > 0
  errors << "unowned files have #{workspace_counts['unowned']} #[allow(clippy::too_many_arguments)] attributes"
end

if errors.empty?
  summary = workspace_ceilings.map { |ws, c| "#{ws}=#{workspace_counts[ws]}/#{c}" }.join(', ')
  puts "structural ratchets passed (#{files_checked} files checked; too_many_arguments: #{summary})"
  exit 0
end

errors.each { |err| warn err }
warn "structural ratchets failed with #{errors.length} issue(s)"
exit 1
RUBY
