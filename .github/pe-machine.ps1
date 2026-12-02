# Fail unless the Windows executable $Path is built for $Expect (X64 or ARM64),
# read from the Machine field of its PE header.
param([string]$Path, [ValidateSet('X64', 'ARM64')][string]$Expect)
$machines = @{ 0x8664 = 'X64'; 0xAA64 = 'ARM64' }
$b = [IO.File]::ReadAllBytes($Path)
$pe = [BitConverter]::ToInt32($b, 0x3C)
$m = [BitConverter]::ToUInt16($b, $pe + 4)
$got = $machines[[int]$m]
if ($got -ne $Expect) { throw ("{0} is machine 0x{1:X4}, expected {2}" -f $Path, $m, $Expect) }
Write-Host "$Path is $got"
