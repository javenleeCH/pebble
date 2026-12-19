# bench.ps1 —— Pebble 性能基线：四个后端在同一数据、两个工作负载上的端到端 wall time。
#
# 用法（仓库根）：
#   .\scripts\bench.ps1                 # 1,000,000 行，每后端 3 次取中位数
#   .\scripts\bench.ps1 -Rows 100000    # 换规模
#
# 前提：target\release\pebble.exe 已按 --features mlir-jit 构建（JIT/AOT 路径需要）：
#   cargo build --release -p pebble-driver --features mlir-jit --locked
#
# 五个工作负载（同一数据源家族）——形状决定路径，路径决定性能：
#   W1 m0 形态：字符串过滤（status=="paid"）+ 字符串分组键（customer_id）
#      ——聚合批与行链批**都不命中**：chain_has_string 检查的是 Scan 的整表列，
#      表里只要有字符串列就拒绝（哪怕查询不碰它）；聚合批还要求聚合直接接
#      终端（having/select/sort/take 在聚合后即拒绝）。全部回退逐行。
#      这是杀手级 Demo 的真实形态。
#   W2 数值查询·字符串表：证明上面的「整表」判定——查询全数值，仍被拒。
#   W3 数值表行链：filter+extend+select —— **行链批命中**（行循环在机器码里）。
#   W5 数值表最小聚合：filter+group_by+agg 直接收终端 —— **聚合批命中**
#      （开放寻址哈希与累加全在机器码里；输出是哈希槽序，对拍顺序不敏感）。
#
# 对拍纪律：基准跑出的结果如果与基准不一致，数字就是谎话——每个后端的输出
# 与首个后端逐行核对（差分即失败），然后才计时。计时包含进程启动（引擎以
# 子进程形态工作是各后端的真实产品路径）。canonical SQL 固定 threads=1——
# 四个引擎都是单线程，公平。

param(
    [int]$Rows = 1000000,
    [int]$Iters = 3
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
Set-Location $repo

$pebble = Join-Path $repo 'target\release\pebble.exe'
if (-not (Test-Path $pebble)) {
    throw "未找到 $pebble —— 先 cargo build --release -p pebble-driver --features mlir-jit --locked"
}
$duckdb = Join-Path $repo 'tools\duckdb.exe'
if (-not (Test-Path $duckdb)) {
    $duckdb = (Get-Command duckdb -ErrorAction SilentlyContinue).Source
    if (-not $duckdb) { throw "未找到 duckdb CLI（PATH 或 tools/duckdb.exe）" }
}

$work = Join-Path $repo "target\bench-$Rows"
New-Item -ItemType Directory -Force -Path $work | Out-Null
$csv = Join-Path $work 'orders_big.csv'
$locks = Join-Path $work 'locks'
New-Item -ItemType Directory -Force -Path $locks | Out-Null

# ---------- 1) 确定性数据集（duckdb 生成，可复现） ----------
# 两张表：orders_big（含字符串列——m0 形态的真实 schema）与 orders_num
# （纯数值——批函数可以命中的表）。同一公式，同一行数。
if (-not (Test-Path $csv)) {
    Write-Host "[1/6] 生成 $Rows 行数据集（duckdb，确定性公式）..."
    $csvUri = $csv.Replace('\', '/')
    $sql = @"
COPY (
  SELECT i AS order_id,
         CASE WHEN i % 10 < 7 THEN 'paid' WHEN i % 10 < 9 THEN 'open' ELSE 'refund' END AS status,
         CASE WHEN i % 17 = 0 THEN NULL ELSE ((i * 7919) % 100000) - 5000 END AS amount,
         ROUND((i % 1000) / 10.0, 1) AS score,
         'c' || (i % 1000) AS customer_id
  FROM range(1, $Rows + 1) AS t(i)
) TO '$csvUri' (FORMAT CSV, HEADER, DELIMITER ',');
"@
    $sql | & $duckdb -batch 2>&1 | Out-Null
    if (-not (Test-Path $csv)) { throw "数据集生成失败" }
}
$numCsv = Join-Path $work 'orders_num.csv'
if (-not (Test-Path $numCsv)) {
    $numUri = $numCsv.Replace('\', '/')
    $sql = @"
COPY (
  SELECT i AS order_id,
         CASE WHEN i % 17 = 0 THEN NULL ELSE ((i * 7919) % 100000) - 5000 END AS amount,
         ROUND((i % 1000) / 10.0, 1) AS score,
         (i % 1000) AS cust_n,
         (i % 3) AS bucket
  FROM range(1, $Rows + 1) AS t(i)
) TO '$numUri' (FORMAT CSV, HEADER, DELIMITER ',');
"@
    $sql | & $duckdb -batch 2>&1 | Out-Null
    if (-not (Test-Path $numCsv)) { throw "数值数据集生成失败" }
}

# ---------- 2) lock（pebble lock 正经生成——schema_hash 覆盖 lock 主体，手改定位必被拒） ----------
$lockFile = Join-Path $locks 'orders_big_csv.lock.json'
$locator = $csv.Replace('\', '/')
& $pebble lock table $locator order_id:i64 status:string amount:i64? score:f64 customer_id:string --out $lockFile | Out-Null
if (-not (Test-Path $lockFile)) { throw "lock 生成失败" }
$numLocator = $numCsv.Replace('\', '/')
$numLock = Join-Path $locks 'orders_num_csv.lock.json'
& $pebble lock table $numLocator order_id:i64 amount:i64? score:f64 cust_n:i64 bucket:i64 --out $numLock | Out-Null
if (-not (Test-Path $numLock)) { throw "数值表 lock 生成失败" }

# ---------- 3) 四个工作负载 ----------
$workloads = @(
    @{ Tag = 'W1-m0-形态（字符串过滤+分组→逐行路径）'
       Header = 'customer_id,order_count,revenue'
       DataFile = $csv
       Program = @"
Table("$locator") as o
  .filter(o.status == "paid" && o.amount != null)
  .group_by(o.customer_id)
  .agg(
    order_count = count(),
    revenue = sum(o.amount),
  )
  .filter(revenue >= 10000)
  .select(customer_id, order_count, revenue)
  .sort(revenue desc)
  .take(10)
  .collect()
"@ }
    @{ Tag = 'W2-数值查询·字符串表（整表字符串列→批拒绝）'
       Header = 'order_id,amount,doubled'
       DataFile = $csv
       Program = @"
Table("$locator") as o
  .filter(o.amount != null && o.amount >= 0)
  .extend({ doubled = o.amount * 2 })
  .select(order_id, amount, doubled)
  .take(10)
  .collect()
"@ }
    @{ Tag = 'W3-数值表行链（批函数命中）'
       Header = 'order_id,amount,doubled'
       DataFile = $numCsv
       Program = @"
Table("$numLocator") as o
  .filter(o.amount != null && o.amount >= 0)
  .extend({ doubled = o.amount * 2 })
  .select(order_id, amount, doubled)
  .take(10)
  .collect()
"@ }
    @{ Tag = 'W5-数值表最小聚合（聚合批命中·哈希槽序）'
       Header = 'bucket,order_count,revenue'
       DataFile = $numCsv
       Unordered = $true
       Program = @"
Table("$numLocator") as o
  .filter(o.amount != null && o.amount >= 0)
  .group_by(o.bucket)
  .agg(
    order_count = count(),
    revenue = sum(o.amount),
  )
  .collect()
"@ }
)

function Invoke-Backend([string]$Backend, [string]$OutDir, [string]$Header) {
    $stdout = & $pebble run $OutDir --backend $Backend 2>$null
    if ($LASTEXITCODE -ne 0) { throw "run --backend $Backend 失败（$OutDir）" }
    # 只保留数据行（剥警告/回执/状态行；aot 的 stdout 是完整 CSV 含表头行，
    # 其余后端的摘要不含——语义相同、格式不同，对拍时统一剥掉表头）
    ($stdout | Where-Object { $_ -notmatch '^\[警告|^receipt|^run:|行结果' -and $_ -ne $Header }) -join "`n"
}

Write-Host "[2/6] 工作负载编译（build + AOT compile）..."
foreach ($w in $workloads) {
    $out = Join-Path $work ("build_" + $w.Tag.Substring(0, 2))
    $program = Join-Path $work ($w.Tag.Substring(0, 2) + '.pebble')
    $w.Program | Set-Content -Path $program -Encoding utf8NoBOM
    $w['OutDir'] = $out
    if (Test-Path $out) { Remove-Item $out -Recurse -Force }
    & $pebble build $program --locks $locks --out $out 2>&1 | Out-Null
    if (-not (Test-Path (Join-Path $out 'plan.sql'))) { throw "build 失败（$($w.Tag)）" }
    & $pebble compile $program --locks $locks --out $out 2>&1 | Out-Null
    if (-not (Test-Path (Join-Path $out 'aot\pipeline.exe'))) { throw "AOT compile 失败（$($w.Tag)）" }
}

# ---------- 4) 对拍 + 计时 ----------
Write-Host "[3/6] 对拍四后端 + 计时（$Iters 次取中位数，含进程启动）..."
$allRows = @()
foreach ($w in $workloads) {
    $out = $w['OutDir']
    $exe = Join-Path $out 'aot\pipeline.exe'
    $reference = $null
    $times = @{}
    foreach ($backend in @('duckdb', 'native', 'native-jit', 'aot')) {
        $result = Invoke-Backend $backend $out $w['Header']
        # W5：聚合批的输出是哈希槽序（非键序）、duckdb 的 GROUP BY 顺序也不承诺——
        # 顺序不敏感对拍（排序后逐行比）
        if ($w['Unordered']) {
            $result = ($result -split "`n" | Sort-Object) -join "`n"
        }
        if (-not $reference) {
            $reference = $result
        } elseif ($result -ne $reference) {
            throw "差分失败：$backend 的输出与 duckdb 不一致（$($w.Tag)）`n${backend}:`n$result`n---`n$reference"
        }
        $samples = @()
        for ($i = 0; $i -lt $Iters; $i++) {
            $sw = [System.Diagnostics.Stopwatch]::StartNew()
            & $pebble run $out --backend $backend 2>$null | Out-Null
            $sw.Stop()
            $samples += $sw.Elapsed.TotalMilliseconds
        }
        $sorted = $samples | Sort-Object
        $times[$backend] = [math]::Round($sorted[[int](($sorted.Count - 1) / 2)], 0)
    }

    # AOT exe 直跑（隔离 driver 开销：无回执/哈希核对，纯「计划加载+解析+执行+渲染」）
    $directSamples = @()
    for ($i = 0; $i -lt $Iters; $i++) {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        & $exe $w['DataFile'] 1>$null 2>$null
        $sw.Stop()
        $directSamples += $sw.Elapsed.TotalMilliseconds
    }
    $directSorted = $directSamples | Sort-Object
    $directMedian = [math]::Round($directSorted[[int](($directSorted.Count - 1) / 2)], 0)

    Write-Host ""
    Write-Host "===== $($w.Tag)（$Rows 行，中位数 ms，$Iters 次采样） ====="
    $table = @(
        [pscustomobject]@{ Backend = 'duckdb (CLI 子进程)';   Ms = $times['duckdb'] },
        [pscustomobject]@{ Backend = 'native (Rust 解释器)'; Ms = $times['native'] },
        [pscustomobject]@{ Backend = 'native-jit (MLIR 机器码，每次运行付编译)'; Ms = $times['native-jit'] },
        [pscustomobject]@{ Backend = 'aot (pipeline.exe，编译已摊销)'; Ms = $times['aot'] },
        [pscustomobject]@{ Backend = 'aot-exe-direct (无 driver 开销)'; Ms = $directMedian }
    )
    $table | Format-Table @{L='Backend';E={$_.Backend}}, @{L='MedianMs';E={$_.Ms}} -AutoSize | Out-String -Width 100 | Write-Host
    foreach ($r in $table) {
        $allRows += [pscustomobject]@{
            Rows = $Rows; Workload = ($w.Tag -replace '（.*$', ''); Backend = $r.Backend; Ms = $r.Ms
        }
    }
}

# ---------- 5) 汇总 CSV ----------
$csvLines = "rows,workload,backend,ms`n" + (($allRows | ForEach-Object { "$($_.Rows),$($_.Workload),$($_.Backend),$($_.Ms)" }) -join "`n")
$csvLines | Set-Content -Path (Join-Path $work 'results.csv') -Encoding utf8NoBOM

# ---------- 6) 报告 ----------
Write-Host "原始数据：$work\results.csv"
Write-Host "（机器：$((Get-CimInstance Win32_Processor).Name)；canonical threads=1——全后端单线程；跨轮方差约 ±20%，看相对序不看绝对值）"
