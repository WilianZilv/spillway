import { useEffect, useMemo, useState } from 'react'
import { Activity, ArrowDownToLine, ArrowUpFromLine, Check, CircleCheck, CircleOff, Files, Hourglass, Network, Server, WifiOff, XCircle } from 'lucide-react'
import { Toaster } from '@/components/ui/sonner'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from '@/components/ui/table'
import { Legend, TimeChart } from '@/components/charts'
import { Logo, ThemeToggle, TokenDialog } from '@/components/shell'
import { Chip, Empty, KV, Meter, SectionTitle, StatTile } from '@/components/spw'
import { api } from '@/lib/api'
import { ago, bytes, compact, dur, num, pct, rate, rateAxis } from '@/lib/format'
import { cn } from '@/lib/utils'

interface Io {
  put_files: number
  put_bytes: number
  read_bytes: number
  failures: number
  inflight: number
}

interface Report {
  ok: boolean
  error: string | null
  free_bytes: number
  total_bytes: number
  is_mount: boolean | null
  probe_ms: number
  at_ms: number
  hung: boolean
}

interface NodeDest {
  id: string
  path: string
  expect_mount: boolean
  report: Report | null
  io: Io
}

interface MasterLink {
  url: string
  advertise: string
  connected: boolean
  connected_since_ms: number
  last_ok_ms: number
  failures: number
  last_error: string | null
  io: Io
  dests: NodeDest[]
}

interface NodeSample {
  t_ms: number
  put_bytes: number
  read_bytes: number
  put_files: number
  failures: number
}

interface NodeView {
  node: { id: string; hostname: string; version: string; started_at_ms: number; listen: string }
  now_ms: number
  totals: Io
  masters: MasterLink[]
  samples: NodeSample[]
}

/** Polls /api/node; `live` is false after a failed poll. */
function useNode(nonce: number): { v: NodeView | null; live: boolean } {
  const [v, setV] = useState<NodeView | null>(null)
  const [live, setLive] = useState(true)
  useEffect(() => {
    let alive = true
    const load = () =>
      api<NodeView>('/api/node')
        .then((d) => {
          if (!alive) return
          setV(d)
          setLive(true)
        })
        .catch(() => alive && setLive(false))
    load()
    const t = setInterval(load, 2000)
    return () => {
      alive = false
      clearInterval(t)
    }
  }, [nonce])
  return { v, live }
}

/** Byte rates between consecutive samples. */
function rates(samples: NodeSample[]) {
  const out: { t_ms: number; write_bps: number; read_bps: number }[] = []
  for (let i = 1; i < samples.length; i++) {
    const a = samples[i - 1]
    const b = samples[i]
    const dt = (b.t_ms - a.t_ms) / 1000
    if (dt <= 0) continue
    out.push({ t_ms: b.t_ms, write_bps: Math.max(0, (b.put_bytes - a.put_bytes) / dt), read_bps: Math.max(0, (b.read_bytes - a.read_bytes) / dt) })
  }
  return out
}

function ProbeChip({ r }: { r: Report | null }) {
  if (!r)
    return (
      <Chip tone="neutral" icon={Hourglass}>
        Verificando
      </Chip>
    )
  if (r.hung)
    return (
      <Chip tone="critical" icon={CircleOff}>
        Travado
      </Chip>
    )
  return r.ok ? (
    <Chip tone="good" icon={CircleCheck}>
      Ok
    </Chip>
  ) : (
    <Chip tone="critical" icon={XCircle}>
      Com falha
    </Chip>
  )
}

function DestTable({ dests }: { dests: NodeDest[] }) {
  if (!dests.length) return <p className="py-6 text-center text-sm text-muted-foreground">Este master ainda não atribuiu destinos a este node.</p>
  return (
    <Table>
      <TableHeader>
        <TableRow>
          <TableHead>Destino</TableHead>
          <TableHead>Teste</TableHead>
          <TableHead className="w-[220px]">Uso</TableHead>
          <TableHead className="text-right">Livre</TableHead>
          <TableHead className="text-right">Teste levou</TableHead>
          <TableHead className="text-right">Recebidos</TableHead>
          <TableHead className="text-right">Lidos</TableHead>
          <TableHead className="text-right">Falhas</TableHead>
          <TableHead className="text-right">Em cópia</TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {dests.map((d) => {
          const r = d.report
          const used = r && r.total_bytes ? r.total_bytes - r.free_bytes : 0
          const usePct = r && r.total_bytes ? (used / r.total_bytes) * 100 : 0
          return (
            <TableRow key={d.id}>
              <TableCell>
                <div className="font-semibold">{d.id}</div>
                <div className="font-mono text-xs text-muted-foreground">
                  {d.path}
                  {d.expect_mount && ' · ponto de montagem'}
                </div>
                {r && !r.ok && r.error && <div className="mt-1 max-w-[420px] text-xs break-words text-critical-fg">{r.error}</div>}
              </TableCell>
              <TableCell>
                <ProbeChip r={r} />
              </TableCell>
              <TableCell>
                {r && r.total_bytes ? (
                  <>
                    <div className="flex text-xs">
                      <span className="text-muted-foreground">
                        {bytes(used)} de {bytes(r.total_bytes)}
                      </span>
                      <span className="flex-1" />
                      <b className="tabular">{pct(usePct)}</b>
                    </div>
                    <Meter value={usePct} scale={100} warnAt={85} critAt={95} label={`Uso ${pct(usePct)}`} />
                  </>
                ) : (
                  <span className="text-xs text-muted-foreground">—</span>
                )}
              </TableCell>
              <TableCell className="tabular text-right">{r && r.total_bytes ? bytes(r.free_bytes) : '—'}</TableCell>
              <TableCell className="tabular text-right">{r ? `${num(Math.round(r.probe_ms))} ms` : '—'}</TableCell>
              <TableCell className="tabular text-right">
                <div>{compact(d.io.put_files)}</div>
                <div className="text-xs text-muted-foreground">{bytes(d.io.put_bytes)}</div>
              </TableCell>
              <TableCell className="tabular text-right">{bytes(d.io.read_bytes)}</TableCell>
              <TableCell className={cn('tabular text-right', d.io.failures > 0 && 'text-critical-fg')}>{num(d.io.failures)}</TableCell>
              <TableCell className="tabular text-right">{num(d.io.inflight)}</TableCell>
            </TableRow>
          )
        })}
      </TableBody>
    </Table>
  )
}

function MasterCard({ m, k, now }: { m: MasterLink; k: number; now: number }) {
  return (
    <Card>
      <CardHeader>
        <div className="flex flex-wrap items-center gap-2.5">
          <span className="grid size-9 shrink-0 place-items-center rounded-lg bg-muted text-muted-foreground">
            <Server className="size-4.5" aria-hidden />
          </span>
          <div className="min-w-0 flex-1">
            <CardTitle className="truncate font-mono text-[14px]">{m.url}</CardTitle>
            <CardDescription>
              Master {k + 1} · alcança este node em <span className="font-mono">{m.advertise}</span>
            </CardDescription>
          </div>
          {m.connected ? (
            <Chip tone="good" icon={Check}>
              Conectado
            </Chip>
          ) : (
            <Chip tone="critical" icon={WifiOff}>
              Sem conexão
            </Chip>
          )}
        </div>
      </CardHeader>
      <CardContent className="flex flex-col gap-4">
        <div className="grid grid-cols-2 gap-3 text-[13px] sm:grid-cols-5">
          <KV k="Conectado há" v={m.connected && m.connected_since_ms ? dur((now - m.connected_since_ms) / 1000) : '—'} />
          <KV k="Último sinal" v={m.last_ok_ms ? ago(m.last_ok_ms) : 'nunca'} />
          <KV k="Recebidos" v={`${compact(m.io.put_files)} · ${bytes(m.io.put_bytes)}`} />
          <KV k="Lidos" v={bytes(m.io.read_bytes)} />
          <KV k="Falhas de cópia" v={num(m.io.failures)} />
        </div>
        {!m.connected && m.last_error && (
          <div className="flex gap-2 rounded-lg bg-critical/8 px-2.5 py-1.5 text-[12.5px] text-critical-fg">
            <CircleOff className="mt-0.5 size-3.5 shrink-0" />
            <span className="min-w-0 break-words">
              {m.last_error}
              {m.failures > 1 && ` · ${num(m.failures)} tentativas seguidas`}
            </span>
          </div>
        )}
        <DestTable dests={m.dests} />
      </CardContent>
    </Card>
  )
}

const SERIES = [
  { key: 'write_bps', label: 'Recebendo dos masters (escrita no disco)', color: 'var(--chart-2)' },
  { key: 'read_bps', label: 'Leitura pelos masters', color: 'var(--chart-3)' },
]

function Body({ v }: { v: NodeView }) {
  const data = useMemo(() => rates(v.samples), [v.samples])
  const nowRate = data.length ? data[data.length - 1] : { write_bps: 0, read_bps: 0 }
  const connected = v.masters.filter((m) => m.connected).length
  const dests = v.masters.reduce((n, m) => n + m.dests.length, 0)
  const failing = v.masters.reduce((n, m) => n + m.dests.filter((d) => d.report && (!d.report.ok || d.report.hung)).length, 0)
  return (
    <div className="flex flex-col gap-6">
      <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
        <StatTile icon={ArrowDownToLine} label="Recebendo agora" value={rate(nowRate.write_bps)} foot={`${num(v.totals.inflight)} cópias em andamento`} />
        <StatTile icon={ArrowUpFromLine} label="Lendo agora" value={rate(nowRate.read_bps)} foot={`${bytes(v.totals.read_bytes)} lidos desde o início`} />
        <StatTile icon={Files} label="Arquivos recebidos" value={compact(v.totals.put_files)} foot={`${bytes(v.totals.put_bytes)} · ${num(v.totals.failures)} falhas`} />
        <StatTile
          icon={Network}
          label="Masters"
          value={`${connected} de ${v.masters.length}`}
          unit="conectados"
          foot={failing ? `${failing} de ${dests} destinos com falha no teste` : `${dests} destinos, todos ok no teste`}
          alert={connected < v.masters.length || failing > 0}
        />
      </div>
      <Card>
        <CardHeader>
          <CardTitle>Vazão</CardTitle>
          <CardDescription>Bytes por segundo nos últimos 15 minutos, somando todos os masters</CardDescription>
        </CardHeader>
        <CardContent>
          <Legend items={SERIES} />
          {data.length > 1 ? <TimeChart data={data} series={SERIES} fmt={rate} axisFmt={rateAxis} /> : <Empty icon={Activity}>Juntando amostras…</Empty>}
        </CardContent>
      </Card>
      <div>
        <SectionTitle>Masters e destinos</SectionTitle>
        <div className="flex flex-col gap-4">
          {v.masters.map((m, k) => (
            <MasterCard key={m.url} m={m} k={k} now={v.now_ms} />
          ))}
        </div>
      </div>
    </div>
  )
}

export function NodePanel() {
  const [nonce, setNonce] = useState(0)
  const { v, live } = useNode(nonce)
  useEffect(() => {
    document.title = v ? `spillway node · ${v.node.id}` : 'spillway node'
  }, [v?.node.id])
  return (
    <div className="min-h-svh bg-muted/40">
      <header className="sticky top-0 z-30 border-b bg-background/85 backdrop-blur">
        <div className="mx-auto flex max-w-[1480px] items-center gap-x-5 px-4 py-2.5 md:px-6">
          <div className="flex min-w-0 items-center gap-2.5">
            <Logo />
            <div className="min-w-0">
              <div className="text-[15px] leading-tight font-semibold tracking-tight">spillway node</div>
              <div className="max-w-[420px] truncate text-xs text-muted-foreground">
                {v ? `${v.node.id} · ${v.node.hostname} · v${v.node.version} · ativo há ${dur((v.now_ms - v.node.started_at_ms) / 1000)}` : 'conectando…'}
              </div>
            </div>
          </div>
          <div className="ml-auto flex items-center gap-3">
            <span className="inline-flex items-center gap-1.5 text-xs text-muted-foreground" title="Atualiza a cada 2 s">
              <i className={cn('size-2 rounded-full', live ? 'bg-good ring-3 ring-good/25' : 'bg-critical')} />
              {live ? 'ao vivo' : 'reconectando'}
            </span>
            <ThemeToggle />
          </div>
        </div>
      </header>
      <main className="mx-auto max-w-[1480px] px-4 pt-5 pb-12 md:px-6">{v ? <Body v={v} /> : <Empty icon={Activity}>Conectando ao node…</Empty>}</main>
      <TokenDialog role="node" onDone={() => setNonce((n) => n + 1)} />
      <Toaster position="bottom-center" richColors />
    </div>
  )
}
