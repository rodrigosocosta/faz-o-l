// Tabela e jogos do Brasileirão (Série A) para o painel dos eventos marcados como
// Brasileirão. Os dados vêm da API pública da ESPN (sem chave) e ficam em cache aqui,
// então a sala inteira consultando não multiplica as chamadas lá fora. Se a ESPN
// recusar o servidor, o navegador busca direto (ver public/football-core.js).
import express from 'express';
import { logger } from './logger.js';
import { requireUser } from './auth.js';
import { LEAGUES, fetchLeague } from '../public/football-core.js';

export { LEAGUES };

const LIVE_TTL = 20_000; // jogo rolando (ou começando): placar quase em tempo real
const IDLE_TTL = 5 * 60_000;
const SOON = 20 * 60_000; // jogo começa em até 20 min: já atualiza no ritmo de "ao vivo"
const RETRY_TTL = 60_000; // falhou: espera antes de tentar a ESPN de novo

const cache = new Map(); // liga -> { at, ttl, data, error, pending }

async function fetchJson(url) {
  const res = await fetch(url, {
    headers: {
      Accept: 'application/json',
      'User-Agent': 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36',
    },
    signal: AbortSignal.timeout(15_000),
  });
  if (!res.ok) throw new Error(`ESPN respondeu ${res.status}`);
  return res.json();
}

function ttlFor(data) {
  const now = Date.now();
  const hot = data.matches.some((m) => m.state === 'in' || (m.state === 'pre' && m.date && Math.abs(Date.parse(m.date) - now) < SOON));
  return hot ? LIVE_TTL : IDLE_TTL;
}

/** Motivo curto da falha (vai pro log e pra resposta; sem endereços). */
function reason(err) {
  const code = err?.cause?.code || err?.code;
  if (err?.name === 'TimeoutError') return 'tempo esgotado';
  return [err?.message, code].filter(Boolean).join(' ').slice(0, 120) || 'erro desconhecido';
}

export async function leagueData(league) {
  const entry = cache.get(league) || {};
  if (Date.now() - (entry.at || 0) < (entry.ttl || 0)) {
    if (entry.data) return entry.data;
    if (entry.error) throw new Error(entry.error);
  }
  if (entry.pending) return entry.pending;
  const pending = fetchLeague(league, fetchJson).then(
    (data) => {
      cache.set(league, { at: Date.now(), ttl: ttlFor(data), data });
      return data;
    },
    (err) => {
      const why = reason(err);
      logger.warn(`[futebol] Falha ao buscar ${league} na ESPN: ${why}`);
      // Devolve o último que deu certo, se tiver; tenta de novo em 1 min
      cache.set(league, { at: Date.now(), ttl: RETRY_TTL, data: entry.data, error: why });
      if (entry.data) return entry.data;
      throw new Error(why);
    },
  );
  cache.set(league, { ...entry, pending });
  return pending;
}

export function footballRouter() {
  const router = express.Router();
  router.get('/api/football/:league', requireUser, async (req, res) => {
    const league = req.params.league;
    if (!Object.hasOwn(LEAGUES, league)) return res.status(404).json({ error: 'Campeonato não suportado.' });
    try {
      res.set('Cache-Control', 'private, no-cache').json(await leagueData(league));
    } catch (err) {
      // O navegador tenta direto na ESPN quando recebe isto
      res.status(502).json({ error: 'Não deu pra carregar a tabela agora.', reason: err.message, direct: true });
    }
  });
  return router;
}
