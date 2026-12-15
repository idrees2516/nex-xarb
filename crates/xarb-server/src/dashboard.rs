//! The embedded dashboard — a single self-contained HTML page that polls
//! `/api/snapshot` and renders the universe grid, stats, signals and
//! trades. No build step, no CDN.

pub const HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>nex-xarb — unified trading + prediction</title>
<style>
  :root { --bg:#0b0e14; --panel:#11151f; --line:#1e2433; --tx:#d7dce6; --dim:#7a8499;
          --up:#2ecc71; --dn:#e74c3c; --acc:#4da3ff; --warn:#f1c40f; }
  * { box-sizing:border-box; margin:0; padding:0; }
  body { background:var(--bg); color:var(--tx); font:13px/1.45 ui-monospace,SFMono-Regular,Menlo,monospace; padding:16px; }
  h1 { font-size:16px; letter-spacing:.5px; margin-bottom:2px; }
  .sub { color:var(--dim); margin-bottom:14px; font-size:11px; }
  .grid { display:grid; grid-template-columns:repeat(auto-fit,minmax(150px,1fr)); gap:10px; margin-bottom:14px; }
  .card { background:var(--panel); border:1px solid var(--line); border-radius:8px; padding:10px 12px; }
  .card .k { color:var(--dim); font-size:10px; text-transform:uppercase; letter-spacing:.6px; }
  .card .v { font-size:19px; margin-top:3px; }
  .pos { color:var(--up); } .neg { color:var(--dn); }
  table { width:100%; border-collapse:collapse; background:var(--panel); border:1px solid var(--line); border-radius:8px; overflow:hidden; margin-bottom:14px; }
  th, td { padding:6px 9px; text-align:right; border-bottom:1px solid var(--line); font-size:12px; }
  th { color:var(--dim); font-size:10px; text-transform:uppercase; letter-spacing:.5px; background:#0e121c; }
  td:first-child, th:first-child { text-align:left; }
  tr:last-child td { border-bottom:none; }
  .led { display:inline-block; width:8px; height:8px; border-radius:50%; margin-right:4px; background:#2a3245; }
  .led.on { background:var(--up); box-shadow:0 0 6px var(--up); }
  .tag { padding:1px 6px; border-radius:4px; font-size:10px; }
  .tag.live { background:#0d3320; color:var(--up); } .tag.off { background:#251b1b; color:var(--dim); }
  .tag.loading { background:#332a0d; color:var(--warn); }
  .cols { display:grid; grid-template-columns:1.4fr 1fr; gap:14px; }
  @media (max-width:1100px){ .cols { grid-template-columns:1fr; } }
  .sig { padding:4px 9px; border-bottom:1px solid var(--line); font-size:11.5px; display:flex; gap:8px; }
  .sig:last-child { border-bottom:none; }
  .sig .act { min-width:74px; font-weight:700; }
  .act.EXECUTED { color:var(--up); } .act.SKIPPED { color:var(--dim); }
  .act.WATCH { color:var(--warn); } .act.EXIT { color:var(--acc); }
  .sig .why { color:var(--dim); flex:1; }
  .panel h2, .card h2 { font-size:11px; color:var(--dim); text-transform:uppercase; letter-spacing:.6px; margin-bottom:8px; }
  button { background:#1a2233; color:var(--tx); border:1px solid var(--line); border-radius:6px; padding:5px 12px; cursor:pointer; font:inherit; font-size:11px; }
  button:hover { border-color:var(--acc); }
  .bar { height:3px; background:#1a2233; border-radius:2px; margin-top:4px; overflow:hidden; }
  .bar i { display:block; height:100%; background:var(--acc); }
  .ok { color:var(--up); } .bad { color:var(--dn); }
</style>
</head>
<body>
<h1>nex-xarb <span style="color:var(--dim);font-weight:400">— unified trading + prediction · reverse-engineered NEX venue</span></h1>
<div class="sub" id="sub">connecting…</div>

<div class="grid" id="cards"></div>

<div class="cols">
  <div class="panel">
    <h2>Market universe — every series, both sides, every tick</h2>
    <table id="universe">
      <thead><tr>
        <th>market</th><th>status</th><th>price</th><th>fv up</th><th>jump 5s</th>
        <th>pm bid/ask</th><th>net edge ¢</th><th>triggers</th><th>left</th><th>capture</th>
      </tr></thead>
      <tbody></tbody>
    </table>
    <h2>Trades — fills on the reverse-engineered engine</h2>
    <table id="trades">
      <thead><tr><th>#</th><th>market</th><th>side</th><th>shares</th><th>entry ¢</th><th>exit ¢</th><th>status</th><th>net edge ¢</th><th>hedge pnl</th><th>pnl $</th></tr></thead>
      <tbody></tbody>
    </table>
  </div>
  <div class="panel">
    <h2>Controls</h2>
    <div style="margin-bottom:10px">
      <button onclick="ctl('start')">start</button>
      <button onclick="ctl('stop')">stop</button>
      <button onclick="ctl('reset')">reset</button>
    </div>
    <div id="knobs" style="display:grid;grid-template-columns:1fr 90px;gap:6px;align-items:center;margin-bottom:14px"></div>
    <h2>Signal feed</h2>
    <div id="signals" style="background:var(--panel);border:1px solid var(--line);border-radius:8px;max-height:420px;overflow-y:auto"></div>
  </div>
</div>

<script>
const $ = s => document.querySelector(s);
const fmt = (x,d=2) => x==null ? '—' : (+x).toFixed(d);
let KNOBS = null;

async function ctl(type, key, value, id, on) {
  const body = key != null ? {type:'settings', key, value} : (id != null ? {type:'market', id, on} : {type});
  await fetch('/api/control', {method:'POST', body: JSON.stringify(body)});
  poll(true);
}
function knob(key, label, step) {
  return `<label style="color:var(--dim);font-size:11px">${label}</label>
    <input id="kb-${key}" type="number" step="${step}" style="background:#0e121c;color:var(--tx);border:1px solid var(--line);border-radius:6px;padding:4px 8px;font:inherit" onchange="ctl('settings','${key}',this.value)">`;
}

async function poll(force) {
  try {
    const r = await fetch('/api/snapshot');
    const s = JSON.parse(await r.text());
    if (!s.ts && !s.stats) return;
    $('#sub').textContent = `${s.mode} mode · ${s.marketsLive}/${s.marketsTotal} markets live · venue journal ${s.venue.journalEvents.toLocaleString()} events · conservation ${s.venue.invariantsOk ? '✓ ok' : '✗ FAIL'} · trader $${fmt(s.venue.traderBalanceUsd)}`;
    const st = s.stats;
    $('#cards').innerHTML = `
      <div class="card"><div class="k">total pnl</div><div class="v ${st.pnlTotal>=0?'pos':'neg'}">${st.pnlTotal>=0?'+':''}${fmt(st.pnlTotal,3)}</div></div>
      <div class="card"><div class="k">realized</div><div class="v ${st.pnlRealized>=0?'pos':'neg'}">${st.pnlRealized>=0?'+':''}${fmt(st.pnlRealized,3)}</div></div>
      <div class="card"><div class="k">trades</div><div class="v">${st.trades} <span style="font-size:11px;color:var(--dim)">${st.open} open</span></div></div>
      <div class="card"><div class="k">wins / losses / exits</div><div class="v">${st.wins} / ${st.losses} / ${st.exits}</div></div>
      <div class="card"><div class="k">capture</div><div class="v">${s.capture.fired}/${s.capture.opportunities} <span style="font-size:11px;color:var(--dim)">${s.capture.missed} missed</span></div></div>
      <div class="card"><div class="k">avg net edge</div><div class="v">${fmt(s.capture.avgNetEdgeC,1)}¢</div></div>`;
    if (!KNOBS && s.settings) {
      KNOBS = s.settings;
      $('#knobs').innerHTML =
        knob('stakeUsd','stake $',5) + knob('jumpThreshC','jump threshold ¢',5) +
        knob('edgeThreshC','edge threshold ¢',5) + knob('minNetEdgeC','min net edge ¢',0.5) +
        knob('hedgeRatio','hedge ratio',0.1) + knob('minCaptureC','min capture ¢',1);
      for (const [k,v] of Object.entries(KNOBS)) { const el = $('#kb-'+k); if (el) el.value = v; }
    }
    const rows = s.universe.map(v => {
      const t = v.trig, d = v.dnTrig;
      const leds = (g) => `<span class="led ${g.jump?'on':''}"></span><span class="led ${g.above60?'on':''}"></span><span class="led ${g.gap?'on':''}"></span>`;
      return `<tr>
        <td><span style="cursor:pointer" onclick="ctl('market',null,null,'${v.id}',${!v.enabled})">${v.label}</span></td>
        <td><span class="tag ${v.status}">${v.status}</span></td>
        <td>${v.price?fmt(v.price, v.price>100?1:4):'—'}</td>
        <td>${fmt(v.fv,1)}</td>
        <td class="${v.jump5s>0?'pos':(v.jump5s<0?'neg':'')}">${fmt(v.jump5s,1)}</td>
        <td>${v.pmBid!=null?fmt(v.pmBid,1)+'/'+fmt(v.pmAsk,1):'—'}</td>
        <td class="${(v.netEdgeC!=null&&v.netEdgeC>0)?'pos':''}">${v.netEdgeC!=null?fmt(v.netEdgeC,1):'—'}</td>
        <td title="jump · floor · gap">${leds(t)} <span style="color:var(--dim)">${leds(d)}</span></td>
        <td>${v.secondsLeft!=null?Math.max(0,v.secondsLeft)+'s':'—'}</td>
        <td style="color:var(--dim)">${v.capture.fired}/${v.capture.opportunities}</td>
      </tr>`;
    }).join('');
    $('#universe tbody').innerHTML = rows;
    $('#trades tbody').innerHTML = s.trades.slice(0,25).map(t => `<tr>
        <td>${t.id}</td><td>${t.market}</td><td>${t.side}</td><td>${t.shares}</td>
        <td>${fmt(t.priceC,1)}</td><td>${t.exitPxC!=null?fmt(t.exitPxC,1):'—'}</td>
        <td>${t.status}</td><td>${t.netEdgeC!=null?fmt(t.netEdgeC,1):'—'}</td>
        <td class="${(t.hedgePnl!=null&&t.hedgePnl>=0)?'pos':'neg'}">${t.hedgePnl!=null?fmt(t.hedgePnl,2):'—'}</td>
        <td class="${(t.pnlUsd!=null&&t.pnlUsd>=0)?'pos':'neg'}">${t.pnlUsd!=null?fmt(t.pnlUsd,2):'—'}</td>
      </tr>`).join('');
    $('#signals').innerHTML = s.signals.slice(0,30).map(g => `<div class="sig">
        <span class="act ${g.action}">${g.action}</span>
        <span style="min-width:66px">${g.market} ${g.side}</span>
        <span class="why">${g.reason||''}</span>
      </div>`).join('');
  } catch (e) { /* server restarting */ }
}
setInterval(poll, 1000);
poll();
</script>
</body>
</html>
"#;
