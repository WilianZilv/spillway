import { useState } from 'react'
import { Moon, Sun } from 'lucide-react'
import { useTheme } from 'next-themes'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { setAuthNeeded, setToken, useAuthNeeded } from '@/lib/api'

export function Logo() {
  return (
    <svg viewBox="0 0 32 32" className="size-8 shrink-0" aria-hidden>
      <rect width="32" height="32" rx="8" className="fill-brand" />
      <path d="M7 11h18M7 16h12M7 21h7" stroke="white" strokeWidth="3" strokeLinecap="round" />
    </svg>
  )
}

export function ThemeToggle() {
  const { resolvedTheme, setTheme } = useTheme()
  const dark = resolvedTheme === 'dark'
  return (
    <Button variant="outline" size="icon" onClick={() => setTheme(dark ? 'light' : 'dark')} aria-label="Alternar tema">
      {dark ? <Sun /> : <Moon />}
    </Button>
  )
}

export function TokenDialog({ onDone, role = 'master' }: { onDone: () => void; role?: 'master' | 'node' }) {
  const open = useAuthNeeded()
  const [v, setV] = useState('')
  return (
    <Dialog open={open} onOpenChange={() => {}}>
      <DialogContent showCloseButton={false}>
        <form
          className="grid gap-4"
          onSubmit={(e) => {
            e.preventDefault()
            setToken(v.trim())
            setAuthNeeded(false)
            onDone()
          }}
        >
          <DialogHeader>
            <DialogTitle>Acesso ao painel</DialogTitle>
            <DialogDescription>
              {role === 'master' ? (
                <>
                  Este master exige um token (<span className="font-mono">web.token</span>).
                </>
              ) : (
                <>
                  Este node aceita o token do cluster de qualquer master que ele atende (<span className="font-mono">cluster.token</span>).
                </>
              )}
            </DialogDescription>
          </DialogHeader>
          <Input type="password" autoFocus value={v} onChange={(e) => setV(e.target.value)} placeholder="Token" autoComplete="current-password" />
          <DialogFooter>
            <Button type="submit">Entrar</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}
