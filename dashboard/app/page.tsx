'use client';

import { useCallback, useEffect, useRef, useState } from 'react';

type BotStatus = { cash:number; equity:number; position_quantity:number|null; entry_price:number|null; last_price:number; updated_at:number };
type Config = {
  symbol:string; interval:string; fast_ema:number; slow_ema:number; starting_cash:number;
  mode:'paper'|'testnet'|'live'; strategy:string; risk_per_trade:number; position_fraction:number;
  max_order_quote:number; max_drawdown:number; fee_rate:number; stop_loss:number; take_profit:number;
};
type EntrySnapshot = {
  close_time:number; close:number; fast:number; slow:number; ema200:number;
  rsi14:number|null; volume:number; avg_volume20:number|null;
  bullish_cross:boolean; trend_ok:boolean|null; rsi_ok:boolean|null; volume_ok:boolean|null;
  historical:boolean; last_rejection:{close_time:number; reasons:string[]}|null;
};
type Market = {
  diagnostics?:EntrySnapshot|null;
  bot:BotStatus|null; config:Config;
  health:{ready_for_entries:boolean; reason:string|null};
  control:{drawdown:number; paused:boolean; drawdown_halted:boolean}|null;
  levels:{stop:number; target:number}|null;
  stats:{closed:number; fees:number; expectancy:number|null; profit_factor:number|null};
};
type Snapshot = Market & {trades:Trade[]; equity:Equity[]; candles:Candle[]};
type Trade = { id:number; timestamp:number; side:string; price:number; quantity:number; fee:number; realized_pnl:number; reason:string };
type Equity = { timestamp:number; equity:number };
type Candle = { close_time:number; close:number };

const API = process.env.NEXT_PUBLIC_API_URL ?? 'http://127.0.0.1:3001';
const amount = (value:number|null|undefined, digits=2) => value==null?'—':value.toLocaleString('en-US',{minimumFractionDigits:digits,maximumFractionDigits:digits});
const percent = (value:number) => (value*100).toFixed(2)+'%';
const pairName = (symbol:string) => symbol.replace(/USDT$/, '/USDT');
async function read<T>(path:string):Promise<T> {
  const response=await fetch(API+'/api/'+path,{cache:'no-store',signal:AbortSignal.timeout(8000)});
  if(!response.ok) throw new Error('API unavailable');
  return response.json();
}

function LineChart({ values, color, label }:{ values:number[]; color:string; label:string }) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || values.length < 2) return;
    const draw = () => {
      const rect = canvas.getBoundingClientRect();
      const ratio = window.devicePixelRatio || 1;
      canvas.width = rect.width * ratio; canvas.height = rect.height * ratio;
      const ctx = canvas.getContext('2d'); if (!ctx) return;
      ctx.scale(ratio, ratio);
      const min = Math.min(...values), max = Math.max(...values), range = max - min || 1;
      ctx.clearRect(0, 0, rect.width, rect.height);
      ctx.strokeStyle = 'rgba(255,255,255,.06)'; ctx.lineWidth = 1;
      for (let i=1;i<4;i++) { const y=(rect.height/4)*i; ctx.beginPath();ctx.moveTo(0,y);ctx.lineTo(rect.width,y);ctx.stroke(); }
      ctx.strokeStyle=color;ctx.lineWidth=2.5;ctx.lineJoin='round';ctx.beginPath();
      values.forEach((value,index) => { const x=(index/(values.length-1))*rect.width;const y=rect.height-10-((value-min)/range)*(rect.height-20);if(index===0){ctx.moveTo(x,y)}else{ctx.lineTo(x,y)} });
      ctx.stroke();
    };
    draw(); const observer=new ResizeObserver(draw);observer.observe(canvas);return()=>observer.disconnect();
  }, [values,color]);
  return <canvas ref={canvasRef} className="chart" role="img" aria-label={label}/>;
}

function EntryPanel({market, online}:{market:Market; online:boolean}) {
  const {diagnostics:d, config, health} = market;
  const title = 'Entry checks · ' + pairName(config.symbol);
  if (!d) return <section className="panel checks">
    <div className="panel-head"><h2>{title}</h2></div>
    <p className="check-note">No indicator snapshot available. Check the bot connection and version.</p>
  </section>;
  const rejected = [d.trend_ok,d.rsi_ok,d.volume_ok].includes(false);
  const decision = !d.bullish_cross ? 'Waiting for a fresh bullish crossover'
    : rejected ? 'Crossover rejected by filters' : 'Entry filters passed';
  const average = d.avg_volume20;
  const ratio = average && average>0 ? amount(d.volume/average,2)+'× average' : 'Ratio unavailable';
  const rows = [
    {label:'Fresh crossover',passed:d.bullish_cross,
      value:'EMA '+config.fast_ema+' · '+amount(d.fast),
      detail:'EMA '+config.slow_ema+' · '+amount(d.slow)},
    {label:'Long-term trend',passed:d.trend_ok,
      value:'Close · '+amount(d.close),detail:'Must exceed EMA200 · '+amount(d.ema200)},
    {label:'Momentum',passed:d.rsi_ok,
      value:'RSI14 · '+amount(d.rsi14),detail:'Must exceed 50'},
    {label:'Volume',passed:d.volume_ok,value:ratio,
      detail:amount(d.volume)+' vs '+amount(average)+' · prior 20 bars'}
  ].filter(row=>row.passed!==null);
  const stamp = (ms:number) => new Date(ms).toLocaleString();
  return <section className="panel checks" aria-label={title}>
    <div className="panel-head">
      <div><small>{title.toUpperCase()} · {config.interval}</small><h2>{decision}</h2></div>
      <time dateTime={new Date(d.close_time).toISOString()}>{d.historical?'Startup history':'Closed candle'} · {stamp(d.close_time)}</time>
    </div>
    <div className="checks-grid">
      {rows.map(row=><div key={row.label} className="check-cell">
        <div><span>{row.label}</span><b className={row.passed?'met':'waiting'}>{row.passed?'✓ Met':'– Unmet'}</b></div>
        <strong>{row.value}</strong><p>{row.detail}</p>
      </div>)}
    </div>
    {d.last_rejection&&<p className="check-note"><b>Last rejected crossover · {stamp(d.last_rejection.close_time)}</b>
      {' — '}{d.last_rejection.reasons.join('. ')}.</p>}
    {(!online||!health.ready_for_entries||d.historical||d.bullish_cross&&!rejected)&&
      <p className="check-note">{!online?'Offline. Showing the last snapshot.':
        !health.ready_for_entries?'Entries blocked — '+(health.reason??'check service health'):
        d.historical?'Startup history is for indicator warmup only.':
        'A signal still requires risk, position and exchange checks. Confirm fills in Recent trades.'}</p>}
  </section>;
}

export default function Home() {
  const [markets,setMarkets]=useState<Snapshot[]>([]);
  const [selected,setSelected]=useState('');
  const [online,setOnline]=useState<boolean|null>(null);
  const busy=useRef(false);
  const refresh=useCallback(async()=>{
    if(busy.current) return;
    busy.current=true;
    try {
      const data=await read<{markets:Market[]}>('portfolio');
      const next=await Promise.all(data.markets.map(async market=>{
        const prefix='pairs/'+market.config.symbol+'/';
        const [trades,equity,candles]=await Promise.all([
          read<Trade[]>(prefix+'trades'),read<Equity[]>(prefix+'equity'),read<Candle[]>(prefix+'candles')
        ]);
        return {...market,trades,equity,candles};
      }));
      setMarkets(next);
      setOnline(true);
    } catch {setOnline(false)}
    finally {busy.current=false}
  },[]);
  useEffect(()=>{
    const initial=window.setTimeout(refresh,0);
    const timer=window.setInterval(refresh,5000);
    return ()=>{window.clearTimeout(initial);window.clearInterval(timer)};
  },[refresh]);
  const current=markets.find(m=>m.config.symbol===selected)??markets[0];
  if(!current) return <main className="shell"><div className="hero"><h1>CRUX</h1></div>
    <div className="notice">{online===null?'Connecting to portfolio…':'Portfolio API unavailable. Trading mode and balances are unknown.'}</div>
    <footer><button onClick={refresh}>RETRY</button></footer></main>;

  const {bot,config,levels,stats,trades,equity,candles,control}=current;
  const live=config.mode==='live';
  const total=markets.every(m=>m.bot!=null)?markets.reduce((sum,m)=>sum+(m.bot?.equity??0),0):null;
  const start=markets.reduce((sum,m)=>sum+m.config.starting_cash,0);
  const pnl=total==null?null:total-start;
  const name=pairName(config.symbol);
  const atr=config.strategy==='D';
  const level=(key:'stop'|'target')=>{
    if(bot?.position_quantity) return levels?amount(levels[key],4):'Unconfirmed';
    if(atr) return key==='stop'?'2 × ATR':'3 × ATR';
    return percent(key==='stop'?config.stop_loss:config.take_profit);
  };

  return <main className="shell">
    <header className="topbar">
      <div className="brand"><span className="brand-mark">C</span><div><strong>CRUX</strong><small>MARKET SYSTEMS</small></div></div>
      <div className="market">{name}<em>{config.interval}</em></div>
      <div className={'connection '+(online?'online':'')}><span/>{online?'API CONNECTED':'API OFFLINE'}</div>
    </header>
    <div role="status" className={'environment '+(live?'real':'')}>{live?'LIVE · REAL FUNDS':config.mode.toUpperCase()+' · SIMULATED FUNDS'}</div>
    {!online&&<div role="alert" className="notice">Connection lost. All figures show the last snapshot. Verify orders directly on the exchange.</div>}
    <section className="hero">
      <div><p className="eyebrow">PORTFOLIO EQUITY · USDT</p><h1>{amount(total)}</h1>
        <p className="change">{pnl==null?'Waiting for balances':<span className={pnl>=0?'positive':'negative'}>{pnl>=0?'+':''}{amount(pnl)} USDT ({percent(pnl/start)})</span>} · {amount(start)} initial</p>
      </div>
      <div className="strategy-badge"><small>STRATEGY {config.strategy} · {config.interval}</small>
        <strong>EMA {config.fast_ema} <i>×</i> EMA {config.slow_ema}</strong>
        <p>Long only{atr?' · EMA200 / RSI / volume / ATR':''}</p>
      </div>
    </section>
    <nav className="pairs" aria-label="Select a market">
      {markets.map(m=><button key={m.config.symbol} aria-pressed={current===m} onClick={()=>setSelected(m.config.symbol)}>
        <b>{pairName(m.config.symbol)}</b><strong>{amount(m.bot?.equity)} USDT</strong>
        <span className={online&&m.health.ready_for_entries?'positive':'negative'}>{!online?'Status unknown':m.health.ready_for_entries?'Entries enabled':m.health.reason??'Entries blocked'}</span>
      </button>)}
    </nav>
    {control?.paused&&<div className="notice">{name} entries paused by operator.</div>}
    {control?.drawdown_halted&&<div className="notice">{name} drawdown limit reached. Review the position before resetting.</div>}
    <section className="metrics">
      <article><label>{name} CASH</label><strong>{amount(bot?.cash)}</strong><span>Order cap {amount(config.max_order_quote)} USDT</span></article>
      <article><label>LAST PRICE</label><strong>{amount(bot?.last_price)}</strong><span>{bot?new Date(bot.updated_at).toLocaleString():'Waiting for update'}</span></article>
      <article><label>POSITION</label><strong>{!bot?'—':bot.position_quantity?bot.position_quantity.toFixed(6):'FLAT'}</strong><span>{bot?.entry_price?'Entry '+amount(bot.entry_price):atr?percent(config.risk_per_trade)+' planned risk':percent(config.position_fraction)+' allocation'}</span></article>
      <article><label>DRAWDOWN</label><strong>{control?percent(control.drawdown):'—'}</strong><span>Limit {percent(config.max_drawdown)}</span></article>
    </section>
    <EntryPanel market={current} online={online===true}/>
    <section className="grid">
      <article className="panel performance">
        <div className="panel-head"><div><small>{name} · USDT</small><h2>Equity curve</h2></div><span>{equity.length} SAMPLES</span></div>
        {equity.length>1?<LineChart values={equity.map(x=>x.equity)} color="#b8ff57" label={name+' equity'}/>:<div className="empty-chart">Waiting for equity samples</div>}
        <div className="chart-footer"><span>START {amount(config.starting_cash)}</span><strong>NOW {amount(bot?.equity)}</strong></div>
      </article>
      <article className="panel price-panel">
        <div className="panel-head"><div><small>MARKET</small><h2>{name} close</h2></div><span>BINANCE · {config.interval}</span></div>
        {candles.length>1?<LineChart values={candles.map(x=>x.close)} color="#ff8b5c" label={name+' closing prices'}/>:<div className="empty-chart">Waiting for closed candles</div>}
        <div className="risk-row"><div><small>{bot?.position_quantity?'LAST STOP':'STOP RULE'}</small><b>{level('stop')}</b></div>
          <div><small>{bot?.position_quantity?'LAST TARGET':'TARGET RULE'}</small><b>{level('target')}</b></div>
          <div><small>FEE MODEL / SIDE</small><b>{percent(config.fee_rate)}</b></div></div>
      </article>
    </section>
    <section className="panel ledger">
      <div className="panel-head"><div><small>{config.mode.toUpperCase()} · {name}</small><h2>Recent trades</h2></div><span>LAST {trades.length} ORDERS</span></div>
      <div className="statistics"><span>{stats.closed} sells</span><span>Profit factor {amount(stats.profit_factor)}</span><span>Average net per sell {amount(stats.expectancy,4)} USDT</span><span>Fees {amount(stats.fees,4)} USDT equivalent*</span></div>
      <div className="table-wrap"><table><thead><tr>{['TIME','SIDE','PRICE','QUANTITY','FEE','REALIZED P&L','REASON'].map(h=><th key={h}>{h}</th>)}</tr></thead>
        <tbody>{trades.length?trades.map(t=><tr key={t.id}><td>{new Date(t.timestamp).toLocaleString()}</td>
          <td><b className={'side '+t.side.toLowerCase()}>{t.side}</b></td><td>{amount(t.price,4)}</td>
          <td>{t.quantity.toFixed(8)}</td><td>{amount(t.fee,4)}</td><td className={t.realized_pnl>=0?'positive':'negative'}>{t.side==='SELL'?amount(t.realized_pnl,4):'—'}</td><td>{t.reason}</td>
        </tr>):<tr><td colSpan={7} className="empty-row">No recorded trades for {name}.</td></tr>}</tbody>
      </table></div>
    </section>
    <footer><span>* Third-asset fees excluded from totals</span><button onClick={refresh}>REFRESH DATA</button></footer>
  </main>;
}
