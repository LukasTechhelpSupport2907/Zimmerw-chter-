<?php
$k = $_GET['k'] ?? '';
if (!is_string($k) || !preg_match('/^zw-[0-9a-f]{24}$/D', $k)) { http_response_code(404); exit; }
$f = sys_get_temp_dir() . "/$k.jpg";
header('Cache-Control: no-store');
header('Referrer-Policy: no-referrer');
if ($_SERVER['REQUEST_METHOD'] === 'POST') {
    $d = file_get_contents('php://input', false, null, 0, 200000);
    if (substr($d, 0, 2) === "\xFF\xD8") { file_put_contents("$f.tmp", $d); rename("$f.tmp", $f); }
    exit;
}
if (isset($_GET['img'])) {
    if (!is_file($f)) { http_response_code(404); exit; }
    header('Content-Type: image/jpeg');
    header('X-Age: ' . (time() - filemtime($f)));
    readfile($f); exit;
}
?><!doctype html><html lang="de"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>Zimmerwächter Live</title>
<body style="margin:0;background:#111;color:#eee;font:16px sans-serif;text-align:center">
<p><button id="b" style="font-size:18px;padding:12px 24px;border-radius:24px">Vollbild &amp; wach bleiben</button></p>
<p id="w"></p>
<p id="s">Verbinde …</p>
<img id="i" alt="" style="width:75vw;max-width:480px;transform:rotate(90deg);margin:12vw 0">
<p>Alarme in der App ntfy, Thema:<br><b><?= $k ?></b></p>
<script>
async function load() {
  try {
    const r = await fetch('?k=<?= $k ?>&img=1&t=' + Date.now(), {signal: AbortSignal.timeout(15000)});
    if (!r.ok) throw 0;
    const age = +r.headers.get('X-Age');
    URL.revokeObjectURL(i.src);
    i.src = URL.createObjectURL(await r.blob());
    s.textContent = age < 10 ? '● Live' : 'Letztes Bild vor ' + age + ' s';
  } catch (e) { s.textContent = 'Keine Verbindung, versuche erneut …'; }
  setTimeout(load, 1500);
}
load();
let lock = null;
async function awake() {
  if (document.visibilityState !== 'visible' || (lock && !lock.released)) return;
  try { lock = await navigator.wakeLock.request('screen'); w.textContent = 'Bildschirm bleibt an'; }
  catch (e) { w.textContent = 'Bildschirm kann ausgehen: Display-Timeout höher stellen'; }
}
b.onclick = () => { document.documentElement.requestFullscreen?.().catch(() => {}); awake(); };
document.addEventListener('visibilitychange', awake);
setInterval(awake, 10000);
addEventListener('beforeunload', e => { e.preventDefault(); e.returnValue = ''; });
awake();
</script></body></html>
