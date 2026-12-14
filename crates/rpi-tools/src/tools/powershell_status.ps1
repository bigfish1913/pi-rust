# Run in a private scope before the wrapper dot-sources the staged file.
param($path)
$ErrorActionPreference = 'Stop'
$parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($path, [ref]$null, [ref]$parseErrors)
if ($parseErrors.Count) { throw $parseErrors[0] }

# A named block cannot be followed by ordinary statements. Insert the check
# before its closing brace, even with trailing comments or nested blocks.
$block = $ast.EndBlock
if (!$block) { $block = $ast.ProcessBlock }
if (!$block) { $block = $ast.BeginBlock }
if (!$block) { return }
$source = $ast.Extent.Text
$offset = if ($block.Unnamed) { $source.Length } else { $block.Extent.EndOffset - 1 }

# Capture the last statement's status inside the script. Dot-sourcing only
# reports the invocation's own success. A fresh strict-mode process may not
# have run any native command, so LASTEXITCODE need not exist yet.
$status = @'

if ($?) { exit 0 }
if (!$ExecutionContext.SessionState.PSVariable.Get('LASTEXITCODE')) { exit 1 }
# Windows PowerShell 5.1 can mark redirected native stderr as a failure.
if ($LASTEXITCODE -eq 0 -and $Error.Count -and $Error[0].FullyQualifiedErrorId -like 'NativeCommandError*') { exit 0 }
if (!$LASTEXITCODE) { exit 1 }
# A nested exit N collapses to 1 under -EncodedCommand. Let the host flush
# output and return the native status instead.
try { $host.SetShouldExit($LASTEXITCODE) } catch { exit 1 }

'@
[IO.File]::WriteAllText($path, $source.Insert($offset, $status), [Text.Encoding]::UTF8)
