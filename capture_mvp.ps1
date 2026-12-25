$port = New-Object System.IO.Ports.SerialPort COM3,115200,None,8,One
$port.ReadTimeout = 500
$port.DtrEnable = $false
$port.Open()
$port.RtsEnable = $true
Start-Sleep -Milliseconds 150
$port.RtsEnable = $false
$deadline = (Get-Date).AddSeconds(25)
$sw = [IO.StreamWriter]::new("cap_mvp.log", $false)
while ((Get-Date) -lt $deadline) {
 try {
  $line = $port.ReadLine()
  $sw.WriteLine($line)
  $sw.Flush()
  Write-Host $line
 } catch [System.TimeoutException] {
 } catch {
 break
 }
}
$sw.Close()
$port.Close()
