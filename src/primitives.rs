//! Native Rust functions registered into the Rhai engine: the whole
//! point of code mode. A script calls these in sequence inside one
//! process instead of the caller issuing N separate tool-calls.

use std::path::{Path, PathBuf};
use crate::denylist;
use crate::sandbox::Sandbox;
use rhai::{Array, Engine, EvalAltResult, Map};
use std::fs;
use std::io::Read as _;
use std::process::Command;
use std::sync::{Arc, Mutex};

/// Captures everything the script prints (via `print`/`debug`) plus its
/// final return value, capped at `cap` bytes. Past the cap, nothing is
/// silently lost: the FULL stream (from byte zero) spills to a temp file
/// so the caller can recover what the cap hid -- truncation that discards
/// the overflow reads as "covered everything" when it didn't (the exact
/// output-ledger lesson from DeepSeek Harness: overflow must be an
/// explicit, recoverable condition, never a shorter string disguised as
/// the whole output). `std::env::temp_dir()` honors `$TMPDIR`, which in
/// the agent harnesses this runs under points at the session scratchpad.
pub struct OutputSink {
    pub buf: String,
    pub cap: usize,
    pub truncated: bool,
    pub spill_path: Option<std::path::PathBuf>,
    /// Maior impressao unica da execucao. O aviso de contexto (#62) precisa
    /// dizer QUEM despejou, nao so que despejou -- quem escreve o script e
    /// um agente, e ele so corrige na proxima invocacao se souber onde foi.
    pub maior_push: usize,
    /// Bytes que o script TENTOU imprimir, somados. Desde que `--max-context`
    /// corta, `buf.len()` para no teto -- usar ele pro aviso faria o corte
    /// silenciar exatamente o alarme que existe por causa do corte.
    pub total_tentado: usize,
    spill_file: Option<fs::File>,
}

impl OutputSink {
    pub fn new(cap: usize) -> Self {
        OutputSink {
            buf: String::new(),
            cap,
            truncated: false,
            spill_path: None,
            maior_push: 0,
            total_tentado: 0,
            spill_file: None,
        }
    }

    pub fn push(&mut self, s: &str) {
        // Conta antes de qualquer corte: o que interessa e o tamanho que o
        // script TENTOU imprimir.
        if s.len() > self.maior_push {
            self.maior_push = s.len();
        }
        self.total_tentado += s.len();
        if self.truncated {
            self.spill(s);
            return;
        }
        let remaining = self.cap.saturating_sub(self.buf.len());
        if s.len() <= remaining {
            self.buf.push_str(s);
        } else {
            // push what fits, on a char boundary
            let mut end = remaining.min(s.len());
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            self.buf.push_str(&s[..end]);
            self.truncated = true;
            // Seed the spill with the full stream so far (everything the
            // cap admitted, i.e. self.buf), then the part of this push the
            // cap rejected -- so the file is the byte-exact full output.
            self.start_spill();
            let seeded = self.buf.clone();
            self.spill(&seeded);
            self.spill(&s[end..]);
        }
    }

    fn start_spill(&mut self) {
        let path = std::env::temp_dir().join(format!("codemode-spill-{}.log", std::process::id()));
        match fs::File::create(&path) {
            Ok(f) => {
                self.spill_file = Some(f);
                self.spill_path = Some(path);
            }
            // Spill is best-effort: if the temp dir is unwritable we
            // degrade to plain truncation (the pre-spill behavior), and
            // spill_path stays None so the caller reports that honestly.
            Err(_) => {
                self.spill_file = None;
                self.spill_path = None;
            }
        }
    }

    fn spill(&mut self, s: &str) {
        use std::io::Write as _;
        if let Some(f) = self.spill_file.as_mut() {
            if f.write_all(s.as_bytes()).is_err() {
                self.spill_file = None;
                self.spill_path = None;
            }
        }
    }

    /// Last `max_bytes` of the spilled full output (line-aligned when
    /// possible) -- the tail preview shown next to the truncation notice,
    /// since the capped buffer already shows the head.
    pub fn tail_preview(&self, max_bytes: usize) -> Option<String> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let path = self.spill_path.as_ref()?;
        let mut f = fs::File::open(path).ok()?;
        let len = f.metadata().ok()?.len();
        let start = len.saturating_sub(max_bytes as u64);
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf);
        // Drop the (likely partial) first line unless we read from byte 0.
        let text = if start > 0 {
            text.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or_else(|| text.into_owned())
        } else {
            text.into_owned()
        };
        Some(text)
    }
}

pub type SharedSink = Arc<Mutex<OutputSink>>;

pub fn register_output_capture(engine: &mut Engine, cap: usize) -> SharedSink {
    let sink: SharedSink = Arc::new(Mutex::new(OutputSink::new(cap)));
    let s1 = sink.clone();
    engine.on_print(move |s| {
        let mut sink = s1.lock().unwrap();
        sink.push(s);
        sink.push("\n");
    });
    let s2 = sink.clone();
    engine.on_debug(move |s, _src, _pos| {
        let mut sink = s2.lock().unwrap();
        sink.push(s);
        sink.push("\n");
    });
    sink
}

fn to_err(msg: impl Into<String>) -> Box<EvalAltResult> {
    msg.into().into()
}

/// `run_shell` com exit != 0 vira ERRO, num ponto de decisão só.
///
/// Até o #78, cada caminho interno decidia sozinho e o resultado era um
/// contrato "depende": `sh -c "exit 7"` engolia, `cargo build` sem Cargo.toml
/// engolia, `git status` fora de repo lançava. Acidente de qual arm tratou o
/// erro, não política -- e quem escreve script não tinha como raciocinar.
///
/// A evidência de que engolir era o padrão errado: na varredura das 9
/// bibliotecas `.codemode/` reais desta máquina, TRÊS gates passavam em
/// silêncio, incluindo o `verify.rhai` do CONTRIBUTING de um repo de produto,
/// cujo ramo de frontend era `print(run_shell("npm run lint && npm run
/// build"))` -- build quebrado, gate verde.
///
/// Quem precisa de tolerância usa `run_shell_full`, que devolve
/// `#{success, exit_code, stdout, stderr}` e continua sem lançar.
///
/// A saída entra na mensagem porque sem ela o erro não diz o que houve; vai
/// truncada porque mensagem de erro também é contexto (#62).
fn falha_de_shell(cmd: &str, codigo: i32, saida: &str) -> Box<EvalAltResult> {
    const LIMITE: usize = 2000;
    let saida = saida.trim_end();
    let corpo = if saida.chars().count() > LIMITE {
        let corte: String = saida.chars().take(LIMITE).collect();
        format!("{corte}\n[... saída truncada]")
    } else {
        saida.to_string()
    };
    let sep = if corpo.is_empty() { "" } else { ":\n" };
    to_err(format!(
        "run_shell: `{cmd}` falhou (exit {codigo}){sep}{corpo}\n         -- use run_shell_full() se a falha for esperada e o script precisar decidir"
    ))
}

// ---- read_file ----

fn read_file_impl(sandbox: &Sandbox, path: &str) -> Result<String, Box<EvalAltResult>> {
    let resolved = sandbox.resolve(path).map_err(to_err)?;
    // Sem `exists()` antes do open: era um `stat` a mais por leitura, e o
    // proprio open ja distingue "nao existe" de "sem permissao" (#43).
    let mut f = fs::File::open(&resolved).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            to_err(format!("read_file: {:?} does not exist", path))
        } else {
            to_err(format!("read_file: {:?}: {e}", path))
        }
    })?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).map_err(|e| to_err(format!("read_file: {:?}: {e}", path)))?;
    String::from_utf8(buf).map_err(|_| to_err(format!("read_file: {:?} is not valid UTF-8", path)))
}

/// Faixa de linhas, 1-based e inclusiva nas duas pontas -- como editor e como
/// `sed -n 'i,jp'`, nao como slice de Rust. Aceita "120-180", "120-" (dali ate
/// o fim) e "120" (so aquela).
///
/// Existe porque `read_file` e a primitiva mais usada da ferramenta (20.729
/// chamadas na telemetria do #58) e lia SEMPRE o arquivo inteiro: um script que
/// precisava de 20 linhas pagava o arquivo todo, e o que fosse impresso virava
/// token de contexto (#61).
///
/// Para em `fim` em vez de ler ate o EOF -- o ganho e nao materializar o resto,
/// nao so nao devolve-lo.
fn faixa_de_linhas(spec: &str) -> Result<(usize, usize), Box<EvalAltResult>> {
    let spec = spec.trim();
    let erro = || {
        to_err(format!(
            "read_file: lines {spec:?} is not a range -- use \"120-180\", \"120-\" or \"120\""
        ))
    };
    let (ini_txt, fim_txt) = match spec.split_once('-') {
        Some((a, "")) => (a, None),
        Some((a, b)) => (a, Some(b)),
        None => (spec, Some(spec)),
    };
    let ini: usize = ini_txt.trim().parse().map_err(|_| erro())?;
    if ini == 0 {
        return Err(to_err("read_file: lines is 1-based; line 0 does not exist"));
    }
    let fim = match fim_txt {
        Some(b) => {
            let f: usize = b.trim().parse().map_err(|_| erro())?;
            if f < ini {
                return Err(to_err(format!(
                    "read_file: lines {spec:?} ends before it starts ({f} < {ini})"
                )));
            }
            f
        }
        None => usize::MAX,
    };
    Ok((ini, fim))
}

fn read_file_faixa(
    sandbox: &Sandbox,
    path: &str,
    spec: &str,
) -> Result<String, Box<EvalAltResult>> {
    use std::io::BufRead;
    let (ini, fim) = faixa_de_linhas(spec)?;
    let resolved = sandbox.resolve(path).map_err(to_err)?;
    let f = fs::File::open(&resolved).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            to_err(format!("read_file: {:?} does not exist", path))
        } else {
            to_err(format!("read_file: {:?}: {e}", path))
        }
    })?;
    let mut out = String::new();
    for (i, linha) in std::io::BufReader::new(f).lines().enumerate() {
        let n = i + 1;
        if n < ini {
            continue;
        }
        if n > fim {
            break;
        }
        let linha =
            linha.map_err(|_| to_err(format!("read_file: {:?} is not valid UTF-8", path)))?;
        out.push_str(&linha);
        out.push('\n');
    }
    Ok(out)
}

fn read_file_result_map(res: Result<String, Box<EvalAltResult>>) -> Map {
    let mut m = Map::new();
    match res {
        Ok(content) => {
            m.insert("ok".into(), true.into());
            m.insert("content".into(), content.into());
            m.insert("error".into(), String::new().into());
        }
        Err(e) => {
            m.insert("ok".into(), false.into());
            m.insert("content".into(), String::new().into());
            m.insert("error".into(), e.to_string().into());
        }
    }
    m
}

fn read_file_opt_impl(sandbox: &Sandbox, path: &str) -> Map {
    read_file_result_map(read_file_impl(sandbox, path))
}

fn read_files_safe_impl(sandbox: &Sandbox, caminhos: Array) -> Map {
    let lista: Vec<String> = caminhos.iter().map(|c| c.to_string()).collect();
    if lista.is_empty() {
        return Map::new();
    }
    const MINIMO_PARA_PARALELIZAR: usize = 400;
    if lista.len() < MINIMO_PARA_PARALELIZAR {
        let mut mapa = Map::new();
        for c in lista {
            mapa.insert(c.as_str().into(), read_file_opt_impl(sandbox, &c).into());
        }
        return mapa;
    }
    let n_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(lista.len());
    let chunk = lista.len().div_ceil(n_threads);
    let mut mapa = Map::new();
    std::thread::scope(|s| {
        let handles: Vec<_> = lista
            .chunks(chunk)
            .map(|fatia| {
                s.spawn(move || {
                    fatia
                        .iter()
                        .map(|c| (c.as_str(), read_file_opt_impl(sandbox, c)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for h in handles {
            for (c, entry) in h.join().unwrap() {
                mapa.insert(c.into(), entry.into());
            }
        }
    });
    mapa
}

/// `read_files(lista)` / `read_files(lista, #{lines: "i-j"})` -- le a lista
/// inteira em paralelo e devolve um mapa caminho -> conteudo.
///
/// Existe porque o custo fixo do codemode ja esta resolvido (medido em 0-20ms,
/// nivel `bash`), e o que ainda serializa e leitura de MUITOS arquivos:
/// `parallel_shell` cobre comando externo, mas closure de Rhai nao atravessa
/// thread no modelo atual -- foi por isso que o v1.0 trocou
/// `parallel(itens, |x| ...)` por `parallel_shell(lista)` (#63).
///
/// A saida e contorna a limitacao em vez de brigar com ela: a lista entra
/// pronta, o trabalho pesado acontece no Rust, e nenhuma closure cruza
/// fronteira. Mesma forma de `glob` e `grep`, que ja sao nativos.
///
/// Mapa, e nao array, porque perder a associacao caminho -> conteudo obrigaria
/// quem chamou a casar por indice -- e indice e exatamente o que se erra.
fn read_files_impl(
    sandbox: &Sandbox,
    caminhos: Array,
    faixa: Option<&str>,
) -> Result<Map, Box<EvalAltResult>> {
    let lista: Vec<String> = caminhos.iter().map(|c| c.to_string()).collect();
    if lista.is_empty() {
        return Ok(Map::new());
    }
    // Valida a faixa UMA vez, antes de despachar: erro de sintaxe repetido em
    // N threads viraria N mensagens iguais para o mesmo engano.
    if let Some(spec) = faixa {
        faixa_de_linhas(spec)?;
    }

    let ler = |caminho: &str| -> Result<String, String> {
        match faixa {
            Some(spec) => read_file_faixa(sandbox, caminho, spec).map_err(|e| e.to_string()),
            None => read_file_impl(sandbox, caminho).map_err(|e| e.to_string()),
        }
    };

    // O ganho vem do custo POR ARQUIVO (resolve + open + stat), nao dos bytes:
    // 200 arquivos de 234KB ficaram levemente MAIS LENTOS em paralelo, enquanto
    // 2.000 arquivos de 50 bytes ficaram 1,40x mais rapidos. Medido nesta
    // maquina, mediana de 9, duas rodadas alternadas por ponto:
    //
    //     50   serial 9,4-11,3ms   paralelo 13,7ms     serial ganha
    //    200   serial 15,1-16,2    paralelo 17,0-17,3  serial ganha
    //    400   serial 22,0-23,6    paralelo 21,4-21,6  empate  <- virada
    //    800   serial 37,7-40,2    paralelo 31,5-32,4  1,20x
    //   1200   serial 52,1-53,2    paralelo 41,2-41,6  1,26x
    //   2000   serial 83,1-89,1    paralelo 61,3-61,6  1,40x
    //
    // Abaixo da virada o setup de thread custa mais que o trabalho, entao a
    // leitura e serial e `read_files` vale so pela ergonomia -- que ja e
    // motivo suficiente para existir.
    const MINIMO_PARA_PARALELIZAR: usize = 400;
    if lista.len() < MINIMO_PARA_PARALELIZAR {
        let mut saida = Map::new();
        for caminho in &lista {
            saida.insert(caminho.as_str().into(), ler(caminho).map_err(to_err)?.into());
        }
        return Ok(saida);
    }

    // Fila compartilhada com N threads FIXAS, nao um spawn por bloco: o padrao
    // em blocos do `parallel_shell` se paga quando cada item custa
    // milissegundos (processo externo), e nao quando custa microssegundos.
    let limite =
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).max(1).min(lista.len());
    let proximo = std::sync::atomic::AtomicUsize::new(0);
    let resultados: Vec<std::sync::Mutex<Option<Result<String, String>>>> =
        (0..lista.len()).map(|_| std::sync::Mutex::new(None)).collect();

    EM_PARALELO.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _guarda = GuardaParalelo;
    std::thread::scope(|escopo| {
        for _ in 0..limite {
            let proximo = &proximo;
            let resultados = &resultados;
            let lista = &lista;
            let ler = &ler;
            escopo.spawn(move || loop {
                let i = proximo.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= lista.len() {
                    break;
                }
                let r = ler(&lista[i]);
                if let Ok(mut slot) = resultados[i].lock() {
                    *slot = Some(r);
                }
            });
        }
    });

    let mut saida = Map::new();
    for (caminho, slot) in lista.iter().zip(resultados) {
        let r = slot
            .into_inner()
            .unwrap_or(None)
            .unwrap_or_else(|| Err("thread do read_files morreu".into()));
        match r {
            // Uma leitura que falha derruba a chamada inteira, como `read_file`
            // faz: devolver o mapa pela metade deixaria o script seguir achando
            // que leu tudo -- resultado errado sem sinal, a falha que o #60
            // corrigiu no glob.
            Ok(conteudo) => {
                saida.insert(caminho.as_str().into(), conteudo.into());
            }
            Err(e) => return Err(to_err(e)),
        }
    }
    Ok(saida)
}

// ---- write_file ----

fn write_file_impl(sandbox: &Sandbox, path: &str, content: &str) -> Result<(), Box<EvalAltResult>> {
    // Mutação (ou comando que pode mutar) invalida o cache de resolução (#37).
    sandbox.cache.invalidar();
    if sandbox.dry {
        eprintln!("codemode: [dry-run] write_file({path:?}, {} bytes)", content.len());
        return Ok(());
    }
    let resolved = sandbox.resolve(path).map_err(to_err)?;
    if let Some(parent) = resolved.parent() {
        fs::create_dir_all(parent).map_err(|e| to_err(format!("write_file: cannot create {:?}: {e}", parent)))?;
    }
    fs::write(&resolved, content).map_err(|e| to_err(format!("write_file: {:?}: {e}", path)))
}

/// A full overwrite that shrinks an existing file to less than this
/// fraction of its size is refused. On 2026-08-19 a batch script whose
/// in-script content assembly came out empty ran `write_file(f, atual +
/// bloco)` over 70 files and replaced every one of them with just
/// `bloco`: `write_file` replaces the whole file, so ANY upstream bug
/// producing a shorter string is silent, total data loss. The read side
/// already fails loud (`read_file` errors, never returns ""), so the
/// remaining hole was the write side trusting whatever it was handed.
/// Half is deliberately coarse: it never fires on a normal rewrite and
/// always fires on a wipe.
fn shrinks_dangerously(old_len: u64, new_len: u64) -> bool {
    old_len > 0 && new_len.saturating_mul(2) < old_len
}

fn write_file_guarded(sandbox: &Sandbox, path: &str, content: &str) -> Result<(), Box<EvalAltResult>> {
    // Mutação (ou comando que pode mutar) invalida o cache de resolução (#37).
    sandbox.cache.invalidar();
    let resolved = sandbox.resolve(path).map_err(to_err)?;
    if let Ok(meta) = fs::metadata(&resolved) {
        if meta.is_file() && shrinks_dangerously(meta.len(), content.len() as u64) {
            return Err(to_err(format!(
                "write_file: recusado — {:?} tem {} bytes e o conteúdo novo tem {} \
                 (menos da metade): isso apaga o arquivo em vez de atualizá-lo. \
                 Use append_file(path, texto) pra acrescentar, edit_file(path, velho, novo) \
                 pra trocar um trecho, ou write_file_force(path, conteudo) se a substituição \
                 total for mesmo intencional.",
                path,
                meta.len(),
                content.len()
            )));
        }
    }
    if sandbox.dry {
        eprintln!("codemode: [dry-run] write_file({path:?}, {} bytes)", content.len());
        return Ok(());
    }
    // Resolve UMA vez: antes, `write_file_guarded` resolvia e chamava
    // `write_file_impl`, que resolvia tudo de novo -- duas travessias de
    // sandbox por escrita (#43).
    if let Some(pai) = resolved.parent() {
        fs::create_dir_all(pai).map_err(|e| to_err(format!("write_file: {:?}: {e}", path)))?;
    }
    fs::write(&resolved, content).map_err(|e| to_err(format!("write_file: {:?}: {e}", path)))
}

// ---- append_file ----

/// The safe way to add to a file: no read step to get wrong, and nothing
/// existing can be lost. This is what a `read_file` + `write_file`
/// "append" loop should have been.
fn append_file_impl(sandbox: &Sandbox, path: &str, content: &str) -> Result<(), Box<EvalAltResult>> {
    // Mutação (ou comando que pode mutar) invalida o cache de resolução (#37).
    sandbox.cache.invalidar();
    if sandbox.dry {
        eprintln!("codemode: [dry-run] append_file({path:?}, {} bytes)", content.len());
        return Ok(());
    }
    use std::io::Write as _;
    let resolved = sandbox.resolve(path).map_err(to_err)?;
    if let Some(parent) = resolved.parent() {
        fs::create_dir_all(parent).map_err(|e| to_err(format!("append_file: cannot create {:?}: {e}", parent)))?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&resolved)
        .map_err(|e| to_err(format!("append_file: {:?}: {e}", path)))?;
    f.write_all(content.as_bytes())
        .map_err(|e| to_err(format!("append_file: {:?}: {e}", path)))
}

// ---- edit_file ----

fn edit_file_impl(sandbox: &Sandbox, path: &str, old: &str, new: &str) -> Result<(), Box<EvalAltResult>> {
    // Mutação (ou comando que pode mutar) invalida o cache de resolução (#37).
    sandbox.cache.invalidar();
    if sandbox.dry {
        eprintln!("codemode: [dry-run] edit_file({path:?}, {} -> {} bytes)", old.len(), new.len());
        return Ok(());
    }
    if old.is_empty() {
        return Err(to_err("edit_file: `old` must not be empty"));
    }
    let content = read_file_impl(sandbox, path)?;
    let count = content.matches(old).count();
    if count == 0 {
        return Err(to_err(format!("edit_file: {:?} not found in {:?}", old, path)));
    }
    if count > 1 {
        return Err(to_err(format!(
            "edit_file: {:?} is not unique in {:?} ({} occurrences); provide more context",
            old, path, count
        )));
    }
    let updated = content.replacen(old, new, 1);
    write_file_impl(sandbox, path, &updated)
}

// ---- run_shell ----

/// Any of these appearing in the command string means it's not a single
/// plain invocation (pipeline, chain, substitution, redirect) -- those go
/// through `sh -c` as before. RTK's own subcommands take plain argv, not
/// shell syntax, so routing a pipeline through `rtk <first-word> ...`
/// would silently drop everything after the first metacharacter.
const SHELL_METACHARS: &[char] = &['|', '&', ';', '>', '<', '`', '$', '(', ')', '\n'];

/// First words worth routing through `rtk`: measured against this repo,
/// `rtk`'s own startup (~3.5ms, `rtk --help` alone) is already more than
/// small/fast commands (`grep -c` on two tiny files: ~2ms raw) cost
/// end-to-end -- routing those through RTK is a net latency loss for no
/// real output-size win, RTK's whole value is trimming *large* output
/// (test runners, build tools, dependency installs). Curated from RTK's
/// own rule categories (Tests/Build/Cargo/PackageManager carry the highest
/// avg-tokens-saved weight; Files/System are the lowest) rather than
/// attempting to introspect RTK's internal rule table at runtime.
const RTK_WORTH_ROUTING: &[&str] = &[
    "cargo", "npm", "npx", "pnpm", "go", "mvn", "dotnet",
    "pytest", "jest", "vitest", "phpunit", "rake", "docker", "kubectl", "git",
    // Added after inspecting real production scripts (PR
    // review scripts): `gh pr diff`/`gh pr view` output on a real PR can run
    // thousands of tokens, and rtk has a dedicated gh filter for exactly
    // this -- these were being missed entirely, running raw through sh -c.
    "gh", "glab",
    // `find`/`grep`: rtk's own global usage history (`rtk gain`, all
    // sessions on this machine, not codemode-specific) shows `rtk find` as
    // the single largest saver by far -- 2.5M of 2.7M total tokens saved,
    // from large directory-tree scans. codemode already has native
    // `glob()`/`grep()` primitives that don't need rtk at all and should be
    // preferred in a script -- but when a script reaches for `run_shell`
    // with real `find`/`grep` flags the primitives don't cover (predicates,
    // context lines, etc.), it deserves the same filtering the top-level
    // Bash tool's hook already gives raw `find`/`grep`, not silent raw
    // passthrough. NOT migrated in-process: unlike cargo_test/git/gh's
    // filters (thin wrappers around already-captured output), rtk's find
    // and grep are full reimplementations (own traversal/search engine via
    // `ignore`/`walkdir`/`rg`), not simple `&str -> String` functions --
    // exposing that cleanly is real, separate work, not a one-line `pub`.
    "find", "grep",
    // `ls`: rtk's global history shows 27+ real `rtk ls -la` calls at
    // 78.3% average savings (rtk HAS a real ls handler, unlike make/yarn/
    // gradle) -- a script's `run_shell("ls -la dir")` was running raw for
    // no reason. Routed via the rtk binary; not in-process (rtk's ls is
    // its own listing implementation, not an output filter).
    "ls",
    // `make` is back: rtk's CLI still has no make handler (thurionapp/
    // rtk#3), but that no longer matters -- ALL make invocations are now
    // handled by the in-process `rtk::filters::make_output` arm in
    // try_in_process_filter (built for exactly the real make-heavy
    // production usage observed), so the rtk-binary tier is never
    // reached for make and its zero-filter passthrough tax never paid.
    "make",
    // `yarn`, `gradle` deliberately NOT here: no real Commands:: handler
    // in rtk (thurionapp/rtk#3) AND zero real usage evidence in any
    // transcript -- routing them would be pure latency tax.
];

/// Tries the in-process (`rtk::filters::*`, zero `rtk`-binary spawn) path
/// for `words`. Returns `None` when this exact invocation isn't one of the
/// shapes an in-process filter actually covers -- the caller falls through
/// to the rtk-binary-spawn tier (`RTK_WORTH_ROUTING`) in that case, which
/// still filters correctly, just not at in-process speed. Returning `None`
/// here must never mean "give up on filtering" -- that would silently
/// regress a command from "filtered via rtk binary" to "raw, unfiltered".
///
/// `cargo test` filters output already captured by a generic spawn
/// (`rtk::filters::cargo_test` is a pure `&str -> String` function). `git
/// log`/`git diff`/`git status` don't work that way: rtk's git filters are
/// coupled to a specific invocation (`git log` needs a
/// `--pretty=format:...---END---` marker RTK injects; plain `git log`
/// output silently misparses without it), so `rtk::filters::git_*` spawn
/// git themselves with that exact shape -- only bare `git log`/`git
/// diff`/`git status` (optionally `git log -N`) match here; anything with
/// other flags returns `None` on purpose rather than risking a semantic
/// mismatch between what the script asked for and what the fixed-shape lib
/// function would actually run.
fn filter_cargo_build_output(raw: &str) -> String {
    let mut kept = Vec::new();
    let mut finished_line = None;
    for line in raw.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("Finished ") {
            finished_line = Some(line);
            continue;
        }
        if trimmed.starts_with("Compiling ")
            || trimmed.starts_with("Checking ")
            || trimmed.starts_with("Downloading ")
            || trimmed.starts_with("Downloaded ")
            || trimmed.starts_with("Locking ")
            || trimmed.starts_with("Updating ")
            || trimmed.starts_with("Fresh ")
            || trimmed.starts_with("Blocking waiting for file lock")
        {
            continue;
        }
        kept.push(line);
    }
    if kept.iter().all(|l| l.trim().is_empty()) {
        if let Some(fin) = finished_line {
            return format!("{fin}\n");
        }
        return "ok\n".to_string();
    }
    if let Some(fin) = finished_line {
        kept.push(fin);
    }
    let mut out = kept.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn is_build_progress_line(trimmed: &str) -> bool {
    if trimmed.contains("error:") || trimmed.contains("warning:") || trimmed.contains("FAILED") {
        return false;
    }
    // xmake: `[ 93%]: compiling.release ...` or `[100%]: build ok!`
    if trimmed.starts_with('[') {
        if let Some(end) = trimmed.find(']') {
            let inside = trimmed[1..end].trim();
            if inside.ends_with('%')
                || inside.split_once('/').is_some_and(|(a, b)| {
                    a.trim().chars().all(|c| c.is_ascii_digit())
                        && b.trim().chars().all(|c| c.is_ascii_digit())
                })
            {
                return true;
            }
        }
    }
    trimmed.starts_with("compiling.")
        || trimmed.starts_with("linking.")
        || trimmed.starts_with("generating.")
        || trimmed.starts_with("archiving.")
        || trimmed.starts_with("-- Configuring done")
        || trimmed.starts_with("-- Generating done")
        || trimmed.starts_with("-- Build files have been written")
}

fn filter_build_progress(raw: &str, success: bool) -> String {
    let mut kept = Vec::new();
    let mut saw_build_ok = false;
    for line in raw.lines() {
        let trimmed = line.trim_start();
        if trimmed.contains("build ok") {
            saw_build_ok = true;
            if success {
                continue;
            }
        }
        if is_build_progress_line(trimmed) {
            continue;
        }
        kept.push(line);
    }
    if kept.iter().all(|l| l.trim().is_empty()) {
        if success {
            return if saw_build_ok { "build ok\n".to_string() } else { "ok\n".to_string() };
        }
        return raw.to_string();
    }
    let mut out = kept.join("\n");
    if success && saw_build_ok {
        out.push_str("\nbuild ok\n");
    } else if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn cap_lines(raw: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    if lines.len() <= max_lines {
        return raw.to_string();
    }
    let mut out = lines[..max_lines].join("\n");
    out.push_str(&format!("\n... ({} more lines)\n", lines.len() - max_lines));
    out
}

fn pattern_has_regex_meta(pat: &str) -> bool {
    pat.chars()
        .any(|c| matches!(c, '.' | '*' | '+' | '?' | '[' | ']' | '(' | ')' | '{' | '}' | '^' | '$' | '|' | '\\'))
}

fn try_in_process_grep(
    words: &[String],
    sandbox: &Sandbox,
    cwd: &Path,
) -> Option<Result<String, Box<EvalAltResult>>> {
    let mut recursive = false;
    let mut ignore_case = false;
    let mut fixed = false;
    let mut positional: Vec<&str> = Vec::new();
    let mut end_of_flags = false;

    for w in &words[1..] {
        if !end_of_flags && w == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && w.starts_with("--") {
            match w.as_str() {
                "--recursive" => recursive = true,
                "--ignore-case" => ignore_case = true,
                "--fixed-strings" => fixed = true,
                "--line-number" | "--with-filename" | "--no-filename" | "--color=never"
                | "--color=always" | "--color=auto" => {}
                _ => return None,
            }
            continue;
        }
        if !end_of_flags && w.starts_with('-') && w.len() > 1 {
            for c in w[1..].chars() {
                match c {
                    'r' | 'R' => recursive = true,
                    'i' => ignore_case = true,
                    'F' => fixed = true,
                    'n' | 'H' | 'h' | 'I' => {}
                    _ => return None,
                }
            }
            continue;
        }
        positional.push(w.as_str());
    }

    let pattern = *positional.first()?;
    if !fixed && pattern_has_regex_meta(pattern) {
        return None;
    }
    let path_args: Vec<&str> = if positional.len() > 1 {
        positional[1..].to_vec()
    } else if recursive {
        vec!["."]
    } else {
        return None;
    };

    let mut roots = Vec::with_capacity(path_args.len());
    for p in &path_args {
        let resolved = sandbox.resolve_in(cwd, p).ok()?;
        roots.push(resolved);
    }

    const MAX_PER_FILE: usize = 30;
    const MAX_TOTAL: usize = 150;
    const MAX_LINE_CHARS: usize = 240;

    let needle_lower = if ignore_case { Some(pattern.to_lowercase()) } else { None };
    let mut out = String::new();
    let mut total_matches = 0usize;
    let mut total_files = 0usize;
    let mut truncated_total = false;

    for start in roots {
        let mut builder = ignore::WalkBuilder::new(&start);
        builder
            .git_ignore(true)
            .git_global(false)
            .git_exclude(true)
            .hidden(false);
        if !recursive && start.is_dir() {
            builder.max_depth(Some(1));
        }

        for entry in builder.build().flatten() {
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.len() > 2 * 1024 * 1024 {
                continue;
            }
            let Ok(bytes) = fs::read(entry.path()) else { continue };
            if bytes.contains(&0) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else { continue };

            let mut file_matches: Vec<(usize, &str)> = Vec::new();
            let mut file_total = 0usize;
            for (idx, line) in text.lines().enumerate() {
                let matched = match &needle_lower {
                    Some(nl) => line.to_lowercase().contains(nl.as_str()),
                    None => line.contains(pattern),
                };
                if matched {
                    file_total += 1;
                    if file_matches.len() < MAX_PER_FILE {
                        file_matches.push((idx + 1, line));
                    }
                }
            }
            if file_total == 0 {
                continue;
            }
            total_files += 1;
            let rel = entry
                .path()
                .strip_prefix(cwd)
                .unwrap_or(entry.path())
                .to_string_lossy()
                .replace('\\', "/");
            out.push_str(&format!("{rel}:\n"));
            for (ln, line) in file_matches {
                if total_matches >= MAX_TOTAL {
                    truncated_total = true;
                    break;
                }
                let trimmed = line.trim();
                let shown: String = if trimmed.chars().count() > MAX_LINE_CHARS {
                    let s: String = trimmed.chars().take(MAX_LINE_CHARS).collect();
                    format!("{s}...")
                } else {
                    trimmed.to_string()
                };
                out.push_str(&format!("  {ln}: {shown}\n"));
                total_matches += 1;
            }
            if file_total > MAX_PER_FILE {
                out.push_str(&format!("  ... ({} more matches in file)\n", file_total - MAX_PER_FILE));
            }
            if truncated_total {
                break;
            }
        }
        if truncated_total {
            break;
        }
    }

    if total_matches == 0 {
        return Some(Err(falha_de_shell(&words.join(" "), 1, "")));
    }
    if truncated_total {
        out.push_str(&format!("... (capped at {MAX_TOTAL} matches across {total_files}+ files)\n"));
    }
    Some(Ok(out))
}

#[cfg(test)]
fn try_in_process_filter(words: &[String], sandbox: &Sandbox) -> Option<Result<String, Box<EvalAltResult>>> {
    try_in_process_filter_in(words, sandbox, &sandbox.root, &[])
}

fn try_in_process_filter_in(
    words: &[String],
    sandbox: &Sandbox,
    cwd: &Path,
    envs: &[(String, String)],
) -> Option<Result<String, Box<EvalAltResult>>> {
    let to_result = |r: Result<String, String>| match r {
        Ok(s) => Ok(s),
        Err(e) => Err(to_err(format!("run_shell: {e}"))),
    };

    match words {
        [cargo, sub, rest @ ..]
            if cargo == "cargo" && matches!(sub.as_str(), "test" | "check" | "clippy" | "build") =>
        {
            let output = {
                let mut c = Command::new("cargo");
                c.arg(sub).args(rest).current_dir(cwd);
                for (k, v) in envs {
                    c.env(k, v);
                }
                exec_com_deadline(c, sandbox.cmd_timeout, &format!("cargo {sub}"))
            };
            let output = match output {
                Ok(o) => o,
                Err(e) => return Some(Err(to_err(format!("run_shell: failed to spawn cargo: {e}")))),
            };
            let mut combined = String::new();
            combined.push_str(&String::from_utf8_lossy(&output.stdout));
            combined.push_str(&String::from_utf8_lossy(&output.stderr));
            let filtered = if sub == "test" {
                rtk::filters::cargo_test(&combined)
            } else {
                filter_cargo_build_output(&combined)
            };
            if !output.status.success() {
                return Some(Err(falha_de_shell(
                    &words.join(" "),
                    output.status.code().unwrap_or(-1),
                    &filtered,
                )));
            }
            Some(Ok(filtered))
        }
        [git, c_flag, dir, rest @ ..] if git == "git" && c_flag == "-C" && !rest.is_empty() => {
            let target = sandbox.resolve_in(cwd, dir).ok()?;
            if !target.is_dir() {
                return None;
            }
            let mut inner = Vec::with_capacity(1 + rest.len());
            inner.push("git".to_string());
            inner.extend(rest.iter().cloned());
            try_in_process_filter_in(&inner, sandbox, &target, envs)
        }
        [git, sub] if git == "git" && sub == "diff" && envs.is_empty() => {
            Some(to_result(rtk::filters::git_diff(cwd, 500)))
        }
        [git, sub] if git == "git" && sub == "status" && envs.is_empty() => {
            Some(to_result(rtk::filters::git_status(cwd)))
        }
        [git, sub] if git == "git" && sub == "log" && envs.is_empty() => {
            Some(to_result(rtk::filters::git_log(cwd, 10)))
        }
        [git, sub, limit_arg] if git == "git" && sub == "log" && envs.is_empty() => limit_arg
            .strip_prefix('-')
            .and_then(|n| n.parse::<usize>().ok())
            .map(|n| to_result(rtk::filters::git_log(cwd, n))),
        [git, sub, flag, rest @ ..]
            if git == "git"
                && ((sub == "diff" && flag == "--stat")
                    || (sub == "log" && flag == "--oneline")
                    || (sub == "show" && flag == "--stat")) =>
        {
            let mut c = Command::new("git");
            c.arg(sub).arg(flag).args(rest).current_dir(cwd);
            for (k, v) in envs {
                c.env(k, v);
            }
            let output = match exec_com_deadline(c, sandbox.cmd_timeout, &format!("git {sub}")) {
                Ok(o) => o,
                Err(e) => return Some(Err(to_err(format!("run_shell: failed to spawn git: {e}")))),
            };
            let mut combined = String::new();
            combined.push_str(&String::from_utf8_lossy(&output.stdout));
            combined.push_str(&String::from_utf8_lossy(&output.stderr));
            if !output.status.success() {
                return Some(Err(falha_de_shell(
                    &words.join(" "),
                    output.status.code().unwrap_or(-1),
                    &combined,
                )));
            }
            Some(Ok(cap_lines(&combined, 120)))
        }
        [grep, ..] if grep == "grep" && !grep_shape_rtk_would_passthrough(words) => {
            try_in_process_grep(words, sandbox, cwd)
        }
        // Everything after "gh pr diff" (PR number, `--repo owner/name`,
        // etc.) passes straight through to the real `gh` invocation -- no
        // fixed-arity restriction like the git arms above, since a bare
        // `gh pr diff` and `gh pr diff 77 --repo owner/repo` are
        // both real, common shapes and neither changes what the filter
        // (compact_diff) needs to do.
        [gh, pr, diff, rest @ ..] if gh == "gh" && pr == "pr" && diff == "diff" && envs.is_empty() => {
            let extra: Vec<&str> = rest.iter().map(|s| s.as_str()).collect();
            Some(to_result(rtk::filters::gh_pr_diff(cwd, &extra)))
        }
        // npx is heavily used in real production transcripts --
        // second only to pnpm among JS tooling. Unlike pnpm (see the long
        // comment on RTK_WORTH_ROUTING for why pnpm's real highest-volume
        // shapes have no filter yet), npx's filter is real and simple: a
        // pure output-boilerplate strip, same one `npm run` uses.
        [npx, rest @ ..] if npx == "npx" && !rest.is_empty() => {
            let output = {
                let mut c = Command::new("npx");
                c.args(rest).current_dir(cwd);
                for (k, v) in envs { c.env(k, v); }
                exec_com_deadline(c, sandbox.cmd_timeout, "npx")
            };
            let output = match output {
                Ok(o) => o,
                Err(e) => return Some(Err(to_err(format!("run_shell: failed to spawn npx: {e}")))),
            };
            let mut combined = String::new();
            combined.push_str(&String::from_utf8_lossy(&output.stdout));
            combined.push_str(&String::from_utf8_lossy(&output.stderr));
            let filtered = rtk::filters::npx(&combined);
            if !output.status.success() {
                return Some(Err(falha_de_shell(
                    &words.join(" "),
                    output.status.code().unwrap_or(-1),
                    &filtered,
                )));
            }
            Some(Ok(filtered))
        }
        // `pnpm test`/`pnpm run <script>` (and the npm equivalents) --
        // pnpm's highest-volume real shapes in production transcripts,
        // previously blocked on rtk's CLI having no filter for them
        // (thurionapp/rtk#3). Unblocked by building the filter in our own
        // fork: `rtk::filters::pnpm_run` is vitest-aware (the runner these
        // scripts actually invoke, per real production usage) with a
        // conservative npm-boilerplate-strip fallback for non-test output.
        // All args pass through to the real pnpm/npm invocation untouched.
        [pm, sub, rest @ ..] if (pm == "pnpm" || pm == "npm") && (sub == "test" || sub == "run") => {
            let output = {
                let mut c = Command::new(pm.as_str());
                c.arg(sub.as_str()).args(rest).current_dir(cwd);
                for (k, v) in envs { c.env(k, v); }
                exec_com_deadline(c, sandbox.cmd_timeout, pm.as_str())
            };
            let output = match output {
                Ok(o) => o,
                Err(e) => return Some(Err(to_err(format!("run_shell: failed to spawn {pm}: {e}")))),
            };
            let mut combined = String::new();
            combined.push_str(&String::from_utf8_lossy(&output.stdout));
            combined.push_str(&String::from_utf8_lossy(&output.stderr));
            let filtered = rtk::filters::pnpm_run(&combined);
            if !output.status.success() {
                return Some(Err(falha_de_shell(
                    &words.join(" "),
                    output.status.code().unwrap_or(-1),
                    &filtered,
                )));
            }
            Some(Ok(filtered))
        }
        // `make <targets...>` -- rtk's CLI has no make handler at all, so
        // this arm intentionally matches EVERY make invocation (the
        // rtk-binary tier would be a zero-filter passthrough tax, see the
        // RTK_WORTH_ROUTING comment). The filter is conservative by
        // design: collapses embedded cargo compile-progress runs, drops
        // Entering/Leaving chatter, passes everything else through.
        [make, rest @ ..] if make == "make" => {
            let output = {
                let mut c = Command::new("make");
                c.args(rest).current_dir(cwd);
                for (k, v) in envs { c.env(k, v); }
                exec_com_deadline(c, sandbox.cmd_timeout, "make")
            };
            let output = match output {
                Ok(o) => o,
                Err(e) => return Some(Err(to_err(format!("run_shell: failed to spawn make: {e}")))),
            };
            let mut combined = String::new();
            combined.push_str(&String::from_utf8_lossy(&output.stdout));
            combined.push_str(&String::from_utf8_lossy(&output.stderr));
            let filtered = rtk::filters::make_output(&combined);
            if !output.status.success() {
                return Some(Err(falha_de_shell(
                    &words.join(" "),
                    output.status.code().unwrap_or(-1),
                    &filtered,
                )));
            }
            Some(Ok(filtered))
        }
        [tool, rest @ ..] if matches!(tool.as_str(), "xmake" | "cmake" | "ninja") => {
            let output = {
                let mut c = Command::new(tool.as_str());
                c.args(rest).current_dir(cwd);
                for (k, v) in envs { c.env(k, v); }
                exec_com_deadline(c, sandbox.cmd_timeout, tool.as_str())
            };
            let output = match output {
                Ok(o) => o,
                Err(e) => return Some(Err(to_err(format!("run_shell: failed to spawn {tool}: {e}")))),
            };
            let mut combined = String::new();
            combined.push_str(&String::from_utf8_lossy(&output.stdout));
            combined.push_str(&String::from_utf8_lossy(&output.stderr));
            let ok = output.status.success();
            let filtered = filter_build_progress(&combined, ok);
            if !ok {
                return Some(Err(falha_de_shell(
                    &words.join(" "),
                    output.status.code().unwrap_or(-1),
                    &filtered,
                )));
            }
            Some(Ok(filtered))
        }
        _ => None,
    }
}

/// `rtk grep` with a format/shape flag (`-c`, `-l`, `-L`, `-o`, `-q` and
/// their long forms) is a guaranteed passthrough: rtk's own search.rs
/// checks `has_format_flag` and re-runs the engine verbatim, filtering
/// nothing -- the agent already chose a minimal output shape. Routing
/// those through rtk is the pure-latency-tax mistake again (~7ms of rtk
/// spawn for byte-identical output), found by re-running the benchmark:
/// `bump_version.rhai`'s tiny `grep -c` verification regressed 7.5ms ->
/// 13.9ms the day grep entered RTK_WORTH_ROUTING. Mirrors rtk's own flag
/// list; short flags are scanned per-letter so clusters like `-rlc` count.
/// Formas cujo roteamento pelo RTK so cobra e nao entrega (#32).
///
/// Medido: comando roteado sem filtro in-process paga **+2,8ms** pelo spawn
/// do binario `rtk`. Faz sentido quando a saida e grande e o filtro corta
/// muito -- `cargo test`, `git diff`. Nao faz sentido nestes dois casos:
///
/// 1. **Saida ja minima**: `git rev-parse HEAD` sao 40 caracteres. Nao ha
///    o que comprimir, so o que pagar.
/// 2. **Saida legivel por maquina**: `gh ... --json ... --jq ...` devolve
///    JSON que o script vai parsear. Passar isso por um filtro de texto e,
///    na melhor hipotese, inutil.
fn saida_ja_e_minima(words: &[String]) -> bool {
    let tem = |flag: &str| words.iter().any(|w| w == flag);
    if tem("--json") || tem("--jq") || tem("--oneline") || tem("--porcelain") || tem("--quiet") {
        return true;
    }
    let sub = words.get(1).map(|s| s.as_str()).unwrap_or("");
    matches!(words[0].as_str(), "git")
        && matches!(
            sub,
            "rev-parse" | "config" | "symbolic-ref" | "remote" | "worktree" | "check-ignore"
        )
}

fn grep_shape_rtk_would_passthrough(words: &[String]) -> bool {
    if words.first().map(|w| w.as_str()) != Some("grep") {
        return false;
    }
    const LONG: &[&str] = &[
        "--count",
        "--count-matches",
        "--files-with-matches",
        "--files-without-match",
        "--only-matching",
        "--quiet",
        "--silent",
    ];
    words[1..].iter().any(|w| {
        LONG.contains(&w.as_str())
            || (w.starts_with('-')
                && !w.starts_with("--")
                && w[1..].chars().any(|c| matches!(c, 'c' | 'l' | 'L' | 'o' | 'q')))
    })
}


/// Comando de shell trivial resolvido em processo (#29).
///
/// O censo de 401 comandos reais escritos por scripts mostrou que **55% sao
/// coisas triviais** -- cat, ls, grep, rm, cp, echo, test, mkdir, touch,
/// head, basename, dirname, true -- e cada uma delas custa 1,5ms a 8,5ms de
/// spawn contra 0,02ms feita aqui dentro.
///
/// Regra de ouro: **so a forma exata**. Qualquer flag fora da lista, glob,
/// metachar ou aridade diferente devolve None e cai no spawn de sempre --
/// divergir do shell de verdade seria pior que ser lento. Todo caminho passa
/// pelo sandbox, igual as primitivas.
fn parse_sed_range(expr: &str) -> Option<(usize, usize)> {
    let inner = expr.strip_suffix('p')?;
    if let Some((a, b)) = inner.split_once(',') {
        let start: usize = a.parse().ok()?;
        let end: usize = b.parse().ok()?;
        if start == 0 || end < start {
            return None;
        }
        Some((start, end))
    } else {
        let line: usize = inner.parse().ok()?;
        if line == 0 {
            return None;
        }
        Some((line, line))
    }
}

fn parse_line_count_flag(flag: &str) -> Option<usize> {
    if let Some(n) = flag.strip_prefix("-n") {
        if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
            return n.parse().ok();
        }
        return None;
    }
    if let Some(n) = flag.strip_prefix('-') {
        if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
            return n.parse().ok();
        }
    }
    None
}

fn try_comando_nativo(words: &[String], sandbox: &Sandbox) -> Option<Result<String, Box<EvalAltResult>>> {
    try_comando_nativo_in(words, sandbox, &sandbox.root)
}

fn try_comando_nativo_in(
    words: &[String],
    sandbox: &Sandbox,
    cwd: &Path,
) -> Option<Result<String, Box<EvalAltResult>>> {
    fn ok(s: String) -> Option<Result<String, Box<EvalAltResult>>> {
        Some(Ok(s))
    }
    let falha = |codigo: i32| -> Option<Result<String, Box<EvalAltResult>>> {
        Some(Err(falha_de_shell(&words.join(" "), codigo, "")))
    };
    let ler = |p: &str| -> Option<String> {
        let alvo = sandbox.resolve_in(cwd, p).ok()?;
        let meta = fs::metadata(&alvo).ok()?;
        if meta.len() > 2 * 1024 * 1024 {
            return None;
        }
        fs::read_to_string(alvo).ok()
    };

    let partes: Vec<&str> = words.iter().map(|s| s.as_str()).collect();
    match partes.as_slice() {
        ["true"] => ok(String::new()),
        ["false"] => falha(1),
        ["pwd"] => ok(format!("{}\n", cwd.display())),

        ["echo", resto @ ..] => ok(format!("{}\n", resto.join(" "))),

        ["cat", arquivos @ ..] if !arquivos.is_empty() && !arquivos.iter().any(|a| a.starts_with('-')) => {
            let mut saida = String::new();
            for a in arquivos {
                // `?` aqui devolve None e manda o comando pro shell: sem
                // inventar mensagem de erro do cat, que o chamador espera no
                // formato do binario real.
                saida.push_str(&ler(a)?);
            }
            ok(saida)
        }

        ["basename", caminho] => {
            ok(format!("{}\n", std::path::Path::new(caminho).file_name()?.to_string_lossy()))
        }
        ["dirname", caminho] => {
            let pai = std::path::Path::new(caminho).parent()?;
            let texto = pai.to_string_lossy();
            ok(format!("{}\n", if texto.is_empty() { "." } else { &texto }))
        }

        ["ls"] | ["ls", "-1"] => listar(sandbox, cwd, "."),
        ["ls", dir] | ["ls", "-1", dir] if !dir.starts_with('-') => listar(sandbox, cwd, dir),

        ["test", "-f", alvo] => {
            let existe = sandbox.resolve_in(cwd, alvo).map(|p| p.is_file()).unwrap_or(false);
            if existe { ok(String::new()) } else { falha(1) }
        }
        ["test", "-d", alvo] => {
            let existe = sandbox.resolve_in(cwd, alvo).map(|p| p.is_dir()).unwrap_or(false);
            if existe { ok(String::new()) } else { falha(1) }
        }
        ["test", "-e", alvo] => {
            let existe = sandbox.resolve_in(cwd, alvo).map(|p| p.exists()).unwrap_or(false);
            if existe { ok(String::new()) } else { falha(1) }
        }

        ["head", arquivo] if !arquivo.starts_with('-') => {
            let conteudo = ler(arquivo)?;
            let mut saida: String =
                conteudo.lines().take(10).map(|l| format!("{l}\n")).collect();
            if saida.is_empty() && !conteudo.is_empty() {
                saida.push('\n');
            }
            ok(saida)
        }
        ["head", "-n", n, arquivo] => {
            let limite: usize = n.parse().ok()?;
            let conteudo = ler(arquivo)?;
            let mut saida: String =
                conteudo.lines().take(limite).map(|l| format!("{l}\n")).collect();
            if saida.is_empty() && !conteudo.is_empty() {
                saida.push('\n');
            }
            ok(saida)
        }
        ["head", flag, arquivo] if parse_line_count_flag(flag).is_some() => {
            let limite = parse_line_count_flag(flag)?;
            let conteudo = ler(arquivo)?;
            let mut saida: String =
                conteudo.lines().take(limite).map(|l| format!("{l}\n")).collect();
            if saida.is_empty() && !conteudo.is_empty() {
                saida.push('\n');
            }
            ok(saida)
        }
        ["tail", arquivo] if !arquivo.starts_with('-') => {
            let conteudo = ler(arquivo)?;
            let lines: Vec<&str> = conteudo.lines().collect();
            let start = lines.len().saturating_sub(10);
            let saida: String = lines[start..].iter().map(|l| format!("{l}\n")).collect();
            ok(saida)
        }
        ["tail", "-n", n, arquivo] if !n.starts_with('+') => {
            let limite: usize = n.parse().ok()?;
            let conteudo = ler(arquivo)?;
            let lines: Vec<&str> = conteudo.lines().collect();
            let start = lines.len().saturating_sub(limite);
            let saida: String = lines[start..].iter().map(|l| format!("{l}\n")).collect();
            ok(saida)
        }
        ["tail", flag, arquivo] if parse_line_count_flag(flag).is_some() => {
            let limite = parse_line_count_flag(flag)?;
            let conteudo = ler(arquivo)?;
            let lines: Vec<&str> = conteudo.lines().collect();
            let start = lines.len().saturating_sub(limite);
            let saida: String = lines[start..].iter().map(|l| format!("{l}\n")).collect();
            ok(saida)
        }
        ["sed", "-n", range, arquivo] if parse_sed_range(range).is_some() => {
            let (start, end) = parse_sed_range(range)?;
            let conteudo = ler(arquivo)?;
            let saida: String = conteudo
                .lines()
                .enumerate()
                .skip(start - 1)
                .take(end - start + 1)
                .map(|(_, l)| format!("{l}\n"))
                .collect();
            ok(saida)
        }

        ["mkdir", "-p", dir] => {
            let alvo = sandbox.resolve_in(cwd, dir).ok()?;
            match fs::create_dir_all(alvo) {
                Ok(()) => ok(String::new()),
                Err(_) => None,
            }
        }
        ["touch", arquivo] => {
            let alvo = sandbox.resolve_in(cwd, arquivo).ok()?;
            if alvo.exists() {
                // `touch` num arquivo existente so mexe no mtime; deixa pro
                // shell, que faz isso direito.
                return None;
            }
            match fs::write(&alvo, "") {
                Ok(()) => ok(String::new()),
                Err(_) => None,
            }
        }
        ["rm", arquivo] | ["rm", "-f", arquivo] => {
            let alvo = sandbox.resolve_in(cwd, arquivo).ok()?;
            if alvo.is_dir() {
                return None;
            }
            match fs::remove_file(&alvo) {
                Ok(()) => ok(String::new()),
                Err(_) if partes[1] == "-f" => ok(String::new()),
                Err(_) => None,
            }
        }
        ["cp", origem, destino] => {
            let de = sandbox.resolve_in(cwd, origem).ok()?;
            let para = sandbox.resolve_in(cwd, destino).ok()?;
            if de.is_dir() || para.is_dir() {
                return None;
            }
            match fs::copy(&de, &para) {
                Ok(_) => ok(String::new()),
                Err(_) => None,
            }
        }
        ["mv", origem, destino] => {
            let de = sandbox.resolve_in(cwd, origem).ok()?;
            let para = sandbox.resolve_in(cwd, destino).ok()?;
            if para.is_dir() {
                return None;
            }
            match fs::rename(&de, &para) {
                Ok(()) => ok(String::new()),
                Err(_) => None,
            }
        }

        // `grep -rn PADRAO CAMINHO`: mesma forma de saida do nosso grep
        // nativo (caminho:linha:texto), que agora respeita .gitignore.
        ["grep", flags, padrao, caminho] if (flags == &"-rn" || flags == &"-nr") && cwd == sandbox.root => {
            Some(grep_impl(sandbox, padrao, caminho))
        }
        _ => None,
    }
}

fn listar(sandbox: &Sandbox, cwd: &Path, dir: &str) -> Option<Result<String, Box<EvalAltResult>>> {
    let alvo = sandbox.resolve_in(cwd, dir).ok()?;
    let entradas = fs::read_dir(alvo).ok()?;
    let mut nomes: Vec<String> = entradas
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        // `ls` sem -a nao mostra oculto.
        .filter(|n| !n.starts_with('.'))
        .collect();
    nomes.sort();
    Some(Ok(nomes.into_iter().map(|n| format!("{n}\n")).collect()))
}


// ---------------------------------------------------------------------------
// Pipeline sem `sh` (#30)
//
// Medido: `run_shell("sh -c 'cat a.txt'")` custa 4,55ms contra 1,66ms do
// spawn direto -- o `sh` intermediario e 3x o custo do comando. E 20% dos
// comandos reais tem metachar; destes, 63 de 85 sao pipe.
//
// A regra e a mesma do caminho nativo: so o subconjunto que da pra executar
// com semantica IDENTICA. Qualquer sinal de shell de verdade -- expansao,
// subshell, glob, `;`, `&&`, variavel -- devolve None e vai pro `sh`, que
// e quem sabe fazer aquilo direito.
// ---------------------------------------------------------------------------

/// Sinais de que so o shell resolve: presentes, nem tentamos.
const SO_O_SHELL_RESOLVE: &[char] =
    &['$', '`', ';', '(', ')', '<', '*', '?', '[', ']', '{', '}', '~', '\\', '\n'];

struct Pipeline {
    etapas: Vec<Vec<String>>,
    /// (caminho, append) do `>` ou `>>` final.
    redireciona: Option<(String, bool)>,
    /// `2>&1` na ultima etapa: junta stderr no stdout.
    junta_stderr: bool,
}

fn parse_pipeline(cmd: &str) -> Option<Pipeline> {
    let mut resto = cmd.trim().to_string();
    let junta_stderr = resto.contains("2>&1");
    if junta_stderr {
        resto = resto.replace("2>&1", " ");
    }
    if resto.contains("&&") || resto.contains("||") || resto.contains('&') {
        return None;
    }
    if resto.chars().any(|c| SO_O_SHELL_RESOLVE.contains(&c)) {
        return None;
    }

    let mut redireciona = None;
    if let Some(pos) = resto.rfind('>') {
        let append = pos > 0 && resto.as_bytes()[pos - 1] == b'>';
        let inicio = if append { pos - 1 } else { pos };
        let alvo = resto[pos + 1..].trim().to_string();
        if alvo.is_empty() || alvo.contains('>') || alvo.split_whitespace().count() != 1 {
            return None;
        }
        redireciona = Some((alvo, append));
        resto.truncate(inicio);
    }
    if resto.contains('>') {
        return None;
    }

    let mut etapas = Vec::new();
    for pedaco in resto.split('|') {
        let palavras = shell_words::split(pedaco).ok()?;
        if palavras.is_empty() {
            return None;
        }
        etapas.push(palavras);
    }
    if etapas.is_empty() || (etapas.len() == 1 && redireciona.is_none()) {
        return None;
    }
    Some(Pipeline { etapas, redireciona, junta_stderr })
}

/// Etapa que consome stdin e da pra fazer em memoria -- o padrao real e
/// `algo | head -20`, `algo | wc -l`, `algo | sort`.
fn filtro_em_memoria(palavras: &[String], entrada: &str) -> Option<String> {
    let p: Vec<&str> = palavras.iter().map(|s| s.as_str()).collect();
    match p.as_slice() {
        ["cat"] => Some(entrada.to_string()),
        ["head"] => Some(entrada.lines().take(10).map(|l| format!("{l}\n")).collect()),
        ["head", "-n", n] => {
            let limite: usize = n.parse().ok()?;
            Some(entrada.lines().take(limite).map(|l| format!("{l}\n")).collect())
        }
        ["tail", "-n", n] => {
            let limite: usize = n.parse().ok()?;
            let linhas: Vec<&str> = entrada.lines().collect();
            let inicio = linhas.len().saturating_sub(limite);
            Some(linhas[inicio..].iter().map(|l| format!("{l}\n")).collect())
        }
        ["wc", "-l"] => Some(format!("{}\n", entrada.lines().count())),
        ["wc", "-c"] => Some(format!("{}\n", entrada.len())),
        ["sort"] => {
            let mut linhas: Vec<&str> = entrada.lines().collect();
            linhas.sort_unstable();
            Some(linhas.iter().map(|l| format!("{l}\n")).collect())
        }
        ["sort", "-u"] => {
            let mut linhas: Vec<&str> = entrada.lines().collect();
            linhas.sort_unstable();
            linhas.dedup();
            Some(linhas.iter().map(|l| format!("{l}\n")).collect())
        }
        ["uniq"] => {
            let mut saida = String::new();
            let mut anterior: Option<&str> = None;
            for l in entrada.lines() {
                if Some(l) != anterior {
                    saida.push_str(l);
                    saida.push('\n');
                }
                anterior = Some(l);
            }
            Some(saida)
        }
        ["grep", padrao] => {
            Some(entrada.lines().filter(|l| l.contains(padrao)).map(|l| format!("{l}\n")).collect())
        }
        ["grep", "-v", padrao] => {
            Some(entrada.lines().filter(|l| !l.contains(padrao)).map(|l| format!("{l}\n")).collect())
        }
        ["grep", "-c", padrao] => {
            Some(format!("{}\n", entrada.lines().filter(|l| l.contains(padrao)).count()))
        }
        _ => None,
    }
}

fn roda_etapa_com_entrada(
    palavras: &[String],
    entrada: &str,
    sandbox: &Sandbox,
    junta_stderr: bool,
) -> Option<String> {
    if let Some(saida) = filtro_em_memoria(palavras, entrada) {
        return Some(saida);
    }
    use std::io::Write;
    use std::process::Stdio;
    let mut c = Command::new(&palavras[0]);
    c.args(&palavras[1..])
        .current_dir(&sandbox.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if junta_stderr { Stdio::piped() } else { Stdio::null() });
    let mut filho = c.spawn().ok()?;
    if let Some(mut stdin) = filho.stdin.take() {
        let dados = entrada.as_bytes().to_vec();
        // Escreve numa thread: pipeline com muita entrada trava se o
        // processo comecar a escrever antes de a gente terminar de mandar.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&dados);
        });
    }
    let saida = filho.wait_with_output().ok()?;
    let mut texto = String::from_utf8_lossy(&saida.stdout).to_string();
    if junta_stderr {
        texto.push_str(&String::from_utf8_lossy(&saida.stderr));
    }
    Some(texto)
}

fn tenta_pipeline(cmd: &str, sandbox: &Sandbox) -> Option<Result<String, Box<EvalAltResult>>> {
    let pipeline = parse_pipeline(cmd)?;
    // Denylist vale por etapa: um `rm -rf /` no meio do pipe e um `rm -rf /`.
    for etapa in &pipeline.etapas {
        if let Some(rule) = denylist::check(&etapa.join(" ")) {
            return Some(Err(Box::new(EvalAltResult::ErrorTerminated(
                format!("denylist:run_shell refused, command matches denylist rule '{rule}'").into(),
                rhai::Position::NONE,
            ))));
        }
    }

    let mut atual = String::new();
    for (i, etapa) in pipeline.etapas.iter().enumerate() {
        let ultima = i == pipeline.etapas.len() - 1;
        let junta = pipeline.junta_stderr && ultima;
        if i == 0 {
            atual = match try_comando_nativo(etapa, sandbox) {
                Some(Ok(saida)) => saida,
                Some(Err(e)) => return Some(Err(e)),
                None => {
                    let mut c = Command::new(&etapa[0]);
                    c.args(&etapa[1..]).current_dir(&sandbox.root);
                    let saida = exec_com_deadline(c, sandbox.cmd_timeout, cmd).ok()?;
                    let mut texto = String::from_utf8_lossy(&saida.stdout).to_string();
                    if junta {
                        texto.push_str(&String::from_utf8_lossy(&saida.stderr));
                    }
                    texto
                }
            };
        } else {
            atual = roda_etapa_com_entrada(etapa, &atual, sandbox, junta)?;
        }
    }

    if let Some((destino, append)) = pipeline.redireciona {
        let alvo = sandbox.resolve(&destino).ok()?;
        let escrita = if append {
            fs::OpenOptions::new().create(true).append(true).open(&alvo).and_then(|mut f| {
                use std::io::Write;
                f.write_all(atual.as_bytes())
            })
        } else {
            fs::write(&alvo, atual.as_bytes())
        };
        return match escrita {
            Ok(()) => Some(Ok(String::new())),
            Err(_) => None,
        };
    }
    Some(Ok(atual))
}

struct UnwrappedShell {
    cwd: Option<std::path::PathBuf>,
    envs: Vec<(String, String)>,
    words: Vec<String>,
    had_rtk: bool,
}

fn split_first_and_and(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut i = 0;
    while i + 1 < bytes.len() {
        let b = bytes[i];
        if escape {
            escape = false;
            i += 1;
            continue;
        }
        if b == b'\\' && !in_single {
            escape = true;
            i += 1;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
        } else if b == b'"' && !in_single {
            in_double = !in_double;
        } else if !in_single && !in_double && b == b'&' && bytes[i + 1] == b'&' {
            return Some((&s[..i], &s[i + 2..]));
        }
        i += 1;
    }
    None
}

fn split_env_assign(tok: &str) -> Option<(&str, &str)> {
    let (k, v) = tok.split_once('=')?;
    let mut chars = k.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((k, v))
}

fn is_rtk_meta_subcommand(sub: &str) -> bool {
    sub.starts_with('-')
        || matches!(
            sub,
            "gain" | "discover" | "proxy" | "init" | "config" | "recall" | "cc-economics"
        )
}

fn unwrap_shell_words(
    mut words: Vec<String>,
    cwd: Option<std::path::PathBuf>,
) -> Option<UnwrappedShell> {
    if words.is_empty() {
        return None;
    }
    let mut envs = Vec::new();
    while words.len() > 1 {
        if let Some((k, v)) = split_env_assign(&words[0]) {
            envs.push((k.to_string(), v.to_string()));
            words.remove(0);
        } else {
            break;
        }
    }
    let mut had_rtk = false;
    if words.len() > 1 && words[0] == "rtk" && !is_rtk_meta_subcommand(&words[1]) {
        words.remove(0);
        had_rtk = true;
    }
    Some(UnwrappedShell { cwd, envs, words, had_rtk })
}

fn unwrap_shell_cmd(
    cmd: &str,
    sandbox: &Sandbox,
    initial_cwd: Option<&Path>,
) -> Option<UnwrappedShell> {
    let mut rest = cmd.trim();
    let mut cur_cwd: Option<std::path::PathBuf> = initial_cwd.map(Path::to_path_buf);

    while rest.starts_with("cd ") || rest.starts_with("cd\t") {
        let (left, right) = split_first_and_and(rest)?;
        let cd_words = shell_words::split(left.trim()).ok()?;
        if cd_words.len() != 2 || cd_words[0] != "cd" {
            return None;
        }
        let dir = &cd_words[1];
        if dir == "-" || dir.starts_with('-') || SHELL_METACHARS.iter().any(|c| dir.contains(*c)) {
            return None;
        }
        let base = cur_cwd.as_deref().unwrap_or(&sandbox.root);
        let resolved = sandbox.resolve_in(base, dir).ok()?;
        if !resolved.is_dir() {
            return None;
        }
        cur_cwd = Some(resolved);
        rest = right.trim_start();
    }

    if rest.is_empty() || SHELL_METACHARS.iter().any(|c| rest.contains(*c)) {
        return None;
    }
    let words = shell_words::split(rest).ok().filter(|w| !w.is_empty())?;
    unwrap_shell_words(words, cur_cwd)
}

enum ChainStep {
    Cd(std::path::PathBuf),
    Export(Vec<(String, String)>),
    Cmd(UnwrappedShell),
}

fn split_and_and_all(cmd: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut rest = cmd.trim();
    while let Some((left, right)) = split_first_and_and(rest) {
        let l = left.trim();
        if l.is_empty() {
            return None;
        }
        parts.push(l);
        rest = right.trim();
    }
    if parts.is_empty() || rest.is_empty() {
        return None;
    }
    parts.push(rest);
    Some(parts)
}

fn parse_and_and_chain(
    cmd: &str,
    sandbox: &Sandbox,
    initial_cwd: Option<&Path>,
) -> Option<Vec<ChainStep>> {
    let segs = split_and_and_all(cmd)?;
    let mut steps = Vec::with_capacity(segs.len());
    let mut cur_cwd = initial_cwd.unwrap_or(&sandbox.root).to_path_buf();

    for seg in segs {
        if SHELL_METACHARS.iter().any(|c| seg.contains(*c)) {
            return None;
        }
        let words = shell_words::split(seg).ok().filter(|w| !w.is_empty())?;
        if words[0] == "cd" {
            if words.len() != 2 || words[1] == "-" || words[1].starts_with('-') {
                return None;
            }
            let resolved = sandbox.resolve_in(&cur_cwd, &words[1]).ok()?;
            if !resolved.is_dir() {
                return None;
            }
            cur_cwd = resolved.clone();
            steps.push(ChainStep::Cd(resolved));
            continue;
        }
        if words[0] == "export" {
            if words.len() < 2 {
                return None;
            }
            let mut pairs = Vec::with_capacity(words.len() - 1);
            for w in &words[1..] {
                let (k, v) = split_env_assign(w)?;
                pairs.push((k.to_string(), v.to_string()));
            }
            steps.push(ChainStep::Export(pairs));
            continue;
        }
        // Reject other state builtins that mutate the shared shell.
        if matches!(
            words[0].as_str(),
            "source" | "." | "alias" | "unalias" | "set" | "unset" | "shift" | "pushd" | "popd"
                | "umask" | "ulimit" | "trap" | "exec"
        ) {
            return None;
        }
        let u = unwrap_shell_words(words, Some(cur_cwd.clone()))?;
        steps.push(ChainStep::Cmd(u));
    }
    Some(steps)
}

fn run_unwrapped_step(
    u: &UnwrappedShell,
    sandbox: &Sandbox,
    cwd: &Path,
    extra_envs: &[(String, String)],
    raw_label: &str,
) -> Result<(String, i32), String> {
    let mut envs = extra_envs.to_vec();
    envs.extend(u.envs.iter().cloned());

    if !sandbox.dry && envs.is_empty() {
        if let Some(res) = try_comando_nativo_in(&u.words, sandbox, cwd) {
            match res {
                Ok(s) => return Ok((s, 0)),
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("exit ") {
                        return Ok((String::new(), 1));
                    }
                    return Err(msg);
                }
            }
        }
    }
    if !sandbox.dry {
        if let Some(res) = try_in_process_filter_in(&u.words, sandbox, cwd, &envs) {
            match res {
                Ok(s) => return Ok((s, 0)),
                Err(e) => {
                    let msg = e.to_string();
                    return Ok((msg, 1));
                }
            }
        }
    }

    let routed = (u.had_rtk || RTK_WORTH_ROUTING.contains(&u.words[0].as_str()))
        && !grep_shape_rtk_would_passthrough(&u.words)
        && !saida_ja_e_minima(&u.words);
    let t = sandbox.cmd_timeout;
    let direto = || {
        let mut c = Command::new(&u.words[0]);
        c.args(&u.words[1..]).current_dir(cwd);
        for (k, v) in &envs {
            c.env(k, v);
        }
        exec_com_deadline(c, t, raw_label)
    };
    let output = if routed {
        let mut c = Command::new("rtk");
        c.args(&u.words).current_dir(cwd);
        for (k, v) in &envs {
            c.env(k, v);
        }
        match exec_com_deadline(c, t, raw_label) {
            Ok(o) => Ok(o),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => direto(),
            Err(e) => Err(e),
        }
    } else {
        match direto() {
            Ok(o) => Ok(o),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut c = Command::new("sh");
                c.arg("-c").arg(u.words.join(" ")).current_dir(cwd);
                for (k, v) in &envs {
                    c.env(k, v);
                }
                exec_com_deadline(c, t, raw_label)
            }
            Err(e) => Err(e),
        }
    }
    .map_err(|e| format!("{e}"))?;
    Ok(colhe(output))
}

fn run_and_and_chain(
    steps: Vec<ChainStep>,
    sandbox: &Sandbox,
    initial_cwd: &Path,
    raw_label: &str,
) -> Result<(String, i32), String> {
    let mut cur_cwd = initial_cwd.to_path_buf();
    let mut cur_envs: Vec<(String, String)> = Vec::new();
    let mut combined = String::new();
    for step in steps {
        match step {
            ChainStep::Cd(d) => cur_cwd = d,
            ChainStep::Export(pairs) => cur_envs.extend(pairs),
            ChainStep::Cmd(u) => {
                let (out, code) = run_unwrapped_step(&u, sandbox, &cur_cwd, &cur_envs, raw_label)?;
                combined.push_str(&out);
                if code != 0 {
                    return Ok((combined, code));
                }
            }
        }
    }
    Ok((combined, 0))
}

fn run_shell_impl(sandbox: &Sandbox, cmd: &str, confirm: bool, cwd: Option<&Path>) -> Result<String, Box<EvalAltResult>> {
    let _em_voo = marca_em_voo("run_shell", cmd);
    conta_verbo(cmd);
    // Mutação (ou comando que pode mutar) invalida o cache de resolução (#37).
    sandbox.cache.invalidar();
    if sandbox.dry {
        eprintln!("codemode: [dry-run] run_shell({cmd:?})");
        return Ok(String::new());
    }
    if let Some(rule) = denylist::check(cmd) {
        if !confirm {
            // ErrorTerminated, not a plain runtime error, on purpose: Rhai
            // scripts can `try`/`catch` runtime errors, and a model-written
            // script that swallows the refusal can hammer the denylist in a
            // loop inside one Bash call (the exact failure DeepSeek Harness
            // shipped: a policy denial surfaced as a catchable ToolCallError,
            // their discussion #532). ErrorTerminated is the one Rhai error
            // try/catch cannot intercept -- a denylist hit aborts the whole
            // script. main.rs tells it apart from the timeout terminator by
            // the "denylist:" token prefix.
            return Err(Box::new(EvalAltResult::ErrorTerminated(
                format!(
                    "denylist:run_shell refused, command matches denylist rule '{rule}'. Pass confirm:true to override if you really mean it."
                )
                .into(),
                rhai::Position::NONE,
            )));
        }
    }

    // A plain single command (no pipes/chains/redirects/substitution)
    // whose first word is a known-heavy tool gets routed for the same
    // output trimming the top-level Bash tool already gets -- otherwise a
    // script's run_shell call silently bypasses RTK entirely and ships raw
    // output (e.g. a full `cargo test` log instead of RTK's ~99.6%-smaller
    // failures-only summary) back into the model's context. Two tiers:
    // an in-process filter call when one's been ported (fastest, zero rtk
    // spawn), otherwise the `rtk` binary itself (still faster than raw for
    // large-output commands, just not as fast as in-process). No separate
    // `rtk --help` availability probe: that was a second full RTK process
    // spawn on top of the routed call itself, doubling the cost it exists
    // to avoid (found by profiling, not assumed) -- instead just attempt
    // the routed spawn and fall back to sh -c only if the OS itself
    // reports the target binary isn't found.
    // Any plain command (no metachars) gets split once; routing decisions
    // hang off the split. Plain-but-unrouted commands used to go through
    // `sh -c` anyway, paying TWO process spawns (sh, then the real
    // command) -- measured at ~3.7ms of pure sh overhead per run_shell
    // call on this machine (`run_shell("true")` cost 8.5ms total against
    // a 4.8ms noop baseline). Now they spawn the target directly, with
    // `sh -c` kept only as the fallback for shell syntax, shell builtins,
    // and anything the direct spawn can't find.
    // Pipeline simples e redirecionamento resolvidos sem o `sh` no meio
    // (#30). Qualquer coisa fora do subconjunto seguro devolve None aqui e
    // segue o caminho de sempre. Com `cwd:` os atalhos ficam de fora: todos
    // assumem a raiz primária, e um deles rodando no diretório errado seria
    // pior que perder o atalho.
    if !sandbox.dry && cwd.is_none() {
        if let Some(resultado) = tenta_pipeline(cmd, sandbox) {
            return resultado;
        }
    }

    let unwrapped = unwrap_shell_cmd(cmd, sandbox, cwd);
    if unwrapped.is_none() {
        if let Some(steps) = parse_and_and_chain(cmd, sandbox, cwd) {
            let base = cwd.unwrap_or(&sandbox.root);
            let (out, code) = run_and_and_chain(steps, sandbox, base, cmd)
                .map_err(|e| to_err(format!("run_shell: {e}")))?;
            if code != 0 {
                return Err(falha_de_shell(cmd, code, &out));
            }
            return Ok(out);
        }
    }
    let effective_cwd: &Path = unwrapped
        .as_ref()
        .and_then(|u| u.cwd.as_deref())
        .or(cwd)
        .unwrap_or(&sandbox.root);

    // Antes de qualquer spawn: o comando trivial resolvido aqui dentro custa
    // 0,02ms contra 1,5-8,5ms de processo (#29). So a forma exata entra.
    if let Some(u) = &unwrapped {
        if !sandbox.dry && u.envs.is_empty() {
            if let Some(resultado) = try_comando_nativo_in(&u.words, sandbox, effective_cwd) {
                return resultado;
            }
        }
        if let Some(result) = try_in_process_filter_in(&u.words, sandbox, effective_cwd, &u.envs) {
            return result;
        }
    }

    let routed = unwrapped.as_ref().is_some_and(|u| {
        (u.had_rtk
            || u.words
                .first()
                .map(|first| RTK_WORTH_ROUTING.contains(&first.as_str()))
                .unwrap_or(false))
            && !grep_shape_rtk_would_passthrough(&u.words)
            && !saida_ja_e_minima(&u.words)
    });

    let t = sandbox.cmd_timeout;
    let base: &Path = cwd.unwrap_or(&sandbox.root);
    let sh_fallback = || {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd).current_dir(base);
        exec_com_deadline(c, t, cmd)
    };
    let output = match &unwrapped {
        Some(u) if routed => {
            let mut c = Command::new("rtk");
            c.args(&u.words).current_dir(effective_cwd);
            for (k, v) in &u.envs { c.env(k, v); }
            match exec_com_deadline(c, t, cmd) {
            Ok(o) => Ok(o),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => sh_fallback(),
            Err(e) => Err(e),
        }}
        Some(u) => {
            let mut c = Command::new(&u.words[0]);
            c.args(&u.words[1..]).current_dir(effective_cwd);
            for (k, v) in &u.envs { c.env(k, v); }
            match exec_com_deadline(c, t, cmd) {
            Ok(o) => Ok(o),
            // NotFound covers shell builtins/functions (`command`, `type`,
            // aliases) that only exist inside a shell -- hand those to sh.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => sh_fallback(),
            Err(e) => Err(e),
        }}
        None => sh_fallback(),
    }
    .map_err(|e| to_err(format!("run_shell: {e}")))?;

    let mut combined = String::new();
    combined.push_str(&String::from_utf8_lossy(&output.stdout));
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        return Err(falha_de_shell(cmd, output.status.code().unwrap_or(-1), &combined));
    }
    Ok(combined)
}

/// Typed sibling of `run_shell` (issue #6, ported from DeepSeek Harness's
/// typed-tool-returns): returns a map `#{stdout, stderr, exit_code,
/// success}` so a script can BRANCH on results programmatically instead of
/// scraping prose. Deliberately does NOT go through the RTK filter tiers:
/// compression exists for text headed back into the model's context, and
/// merging/condensing streams would destroy exactly the raw fields this
/// function's contract promises. Rule of thumb for scripts: output you
/// print/return -> `run_shell` (filtered); output you branch on ->
/// `run_shell_full` (raw, typed). Same denylist gate, same uncatchable
/// refusal.
fn run_shell_full_impl(sandbox: &Sandbox, cmd: &str, confirm: bool, cwd: Option<&Path>) -> Result<Map, Box<EvalAltResult>> {
    let _em_voo = marca_em_voo("run_shell_full", cmd);
    conta_verbo(cmd);
    // Mutação (ou comando que pode mutar) invalida o cache de resolução (#37).
    sandbox.cache.invalidar();
    if sandbox.dry {
        eprintln!("codemode: [dry-run] run_shell_full({cmd:?})");
        let mut m = Map::new();
        m.insert("stdout".into(), String::new().into());
        m.insert("stderr".into(), String::new().into());
        m.insert("exit_code".into(), 0_i64.into());
        m.insert("success".into(), true.into());
        m.insert("dry".into(), true.into());
        return Ok(m);
    }
    if let Some(rule) = denylist::check(cmd) {
        if !confirm {
            return Err(Box::new(EvalAltResult::ErrorTerminated(
                format!(
                    "denylist:run_shell_full refused, command matches denylist rule '{rule}'. Pass confirm:true to override if you really mean it."
                )
                .into(),
                rhai::Position::NONE,
            )));
        }
    }

    let plain = if SHELL_METACHARS.iter().any(|c| cmd.contains(*c)) {
        None
    } else {
        shell_words::split(cmd).ok().filter(|w| !w.is_empty())
    };
    let t = sandbox.cmd_timeout;
    let base: &Path = cwd.unwrap_or(&sandbox.root);
    let sh_fallback = || {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd).current_dir(base);
        exec_com_deadline(c, t, cmd)
    };
    let output = match &plain {
        Some(words) => {
            let mut c = Command::new(&words[0]);
            c.args(&words[1..]).current_dir(base);
            match exec_com_deadline(c, t, cmd) {
                Ok(o) => Ok(o),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => sh_fallback(),
                Err(e) => Err(e),
            }
        }
        None => sh_fallback(),
    }
    .map_err(|e| to_err(format!("run_shell_full: {e}")))?;

    let mut map = Map::new();
    map.insert("stdout".into(), String::from_utf8_lossy(&output.stdout).into_owned().into());
    map.insert("stderr".into(), String::from_utf8_lossy(&output.stderr).into_owned().into());
    map.insert(
        "exit_code".into(),
        rhai::Dynamic::from(output.status.code().unwrap_or(-1) as i64),
    );
    map.insert("success".into(), output.status.success().into());
    Ok(map)
}

// ---- exec: um comando de shell, o caminho do host ----

/// Um comando de shell pelo mesmo cinto de segurança que as primitivas de
/// script usam: denylist, `--cmd-timeout`, o mesmo caminho de spawn e o
/// mesmo roteamento pro RTK. Devolve `(saída combinada, exit code)` em vez
/// de lançar, porque `exec` É o caminho de shell do host -- quem chama
/// ramifica no código de saída, e perdê-lo quebraria todo `if` do agente.
///
/// Existe pra que "todo comando de shell passa pelo codemode" seja verdade
/// sem custar mais que o Bash cru: medido em 7 ms de overhead contra
/// `sh -c`, contra o script Rhai de uma linha que ainda paga a VM.
pub fn exec_one(sandbox: &Sandbox, argv: &[String], confirm: bool) -> Result<(String, i32), String> {
    // A linha só existe para a denylist e para o log. NUNCA para re-split:
    // juntar argv e separar de novo destrói as aspas do chamador, e
    // `exec -- sh -c "exit 7"` virava `sh -c exit 7`, que sai 0. O host
    // teria perdido silenciosamente todo código de saída.
    let linha = argv.join(" ");
    if !confirm {
        if let Some(rule) = denylist::check(&linha) {
            return Err(format!(
                "exec recusado: o comando casa com a regra '{rule}' da denylist. Passe --confirm se for mesmo o que você quer."
            ));
        }
    }
    conta_verbo(&linha);
    let t = sandbox.cmd_timeout;

    // Um argumento só é uma LINHA de shell (pode ter pipe, redirect, `&&`);
    // dois ou mais já são argv e vão direto, sem shell no meio.
    let uma_linha = argv.len() == 1;
    let unwrapped = if uma_linha {
        unwrap_shell_cmd(&argv[0], sandbox, None)
    } else {
        unwrap_shell_words(argv.to_vec(), None)
    };
    let effective_cwd: &Path = unwrapped
        .as_ref()
        .and_then(|u| u.cwd.as_deref())
        .unwrap_or(&sandbox.root);

    // Os mesmos atalhos em processo que o caminho de script já tinha, e que
    // `exec` estava deixando na mesa. Aqui eles valem MAIS: no script o
    // atalho poupa um spawn; aqui poupa o único spawn que restava, e o
    // `codemode` deixa de ser mais caro que o shell pros comandos cobertos.
    // `run_shell` roteado paga codemode -> rtk -> alvo (três processos); o
    // filtro em processo derruba isso para um.
    let atalho: Option<Result<String, Box<EvalAltResult>>> = unwrapped.as_ref().and_then(|u| {
        if u.envs.is_empty() {
            if let Some(res) = try_comando_nativo_in(&u.words, sandbox, effective_cwd) {
                return Some(res);
            }
        }
        try_in_process_filter_in(&u.words, sandbox, effective_cwd, &u.envs)
    });
    // Só o sucesso volta pelo atalho. Na falha ele cai pro spawn de verdade:
    // o erro do atalho é redigido pro caminho de script ("use run_shell_full()"),
    // e `exec` é o shell do host -- quem chama espera a saída do comando, não
    // prosa do codemode. Custa um spawn, e só quando o comando já falhou.
    if let Some(Ok(s)) = atalho {
        return Ok((s, 0));
    }

    let sh_fallback = |linha: &str| {
        let mut c = Command::new("sh");
        c.arg("-c").arg(linha).current_dir(&sandbox.root);
        exec_com_deadline(c, t, linha)
    };
    let Some(ref u) = unwrapped else {
        if uma_linha {
            if let Some(steps) = parse_and_and_chain(&argv[0], sandbox, None) {
                return run_and_and_chain(steps, sandbox, &sandbox.root, &linha)
                    .map_err(|e| format!("exec: {e}"));
            }
            let output = sh_fallback(&argv[0]).map_err(|e| format!("exec: {e}"))?;
            return Ok(colhe(output));
        }
        return Err("exec: comando vazio".into());
    };
    // Mesma tabela que o `run_shell` usa: `exec` e o caminho de script
    // precisam concordar sobre o que vale filtrar, senão o mesmo comando
    // devolve tamanhos diferentes dependendo de quem chamou.
    let routed = (u.had_rtk || RTK_WORTH_ROUTING.contains(&u.words[0].as_str()))
        && !grep_shape_rtk_would_passthrough(&u.words)
        && !saida_ja_e_minima(&u.words);
    let direto = || {
        let mut c = Command::new(&u.words[0]);
        c.args(&u.words[1..]).current_dir(effective_cwd);
        for (k, v) in &u.envs { c.env(k, v); }
        exec_com_deadline(c, t, &linha)
    };
    let output = if routed {
        let mut c = Command::new("rtk");
        c.args(&u.words).current_dir(effective_cwd);
        for (k, v) in &u.envs { c.env(k, v); }
        match exec_com_deadline(c, t, &linha) {
            Ok(o) => Ok(o),
            // rtk ausente não pode derrubar o shell do host.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => direto(),
            Err(e) => Err(e),
        }
    } else {
        match direto() {
            Ok(o) => Ok(o),
            // builtins e funções de shell só existem dentro de um shell.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => sh_fallback(&linha),
            Err(e) => Err(e),
        }
    }
    .map_err(|e| format!("exec: {e}"))?;
    Ok(colhe(output))
}

fn colhe(output: std::process::Output) -> (String, i32) {
    let mut saida = String::from_utf8_lossy(&output.stdout).into_owned();
    saida.push_str(&String::from_utf8_lossy(&output.stderr));
    (saida, output.status.code().unwrap_or(-1))
}

// ---- http_get ----

/// Splits an http(s) URL into (host, explicit port, is_https). Deliberately
/// tiny and strict -- every branch this DOESN'T support (other schemes,
/// userinfo, bracketed IPv6) is refused loudly rather than half-parsed,
/// because a mis-parsed host is an allowlist bypass (the Check Point
/// lesson: every native API reachable from untrusted script code is part
/// of the security boundary).
fn parse_http_host(url: &str) -> Result<(String, Option<u16>, bool), String> {
    let (rest, https) = if let Some(r) = url.strip_prefix("https://") {
        (r, true)
    } else if let Some(r) = url.strip_prefix("http://") {
        (r, false)
    } else {
        return Err(format!("http_get: only http:// and https:// URLs are supported, got {url:?}"));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(format!("http_get: URL {url:?} has no host"));
    }
    if authority.contains('@') {
        return Err(format!("http_get: userinfo (user@host) in URL is not supported: {url:?}"));
    }
    if authority.starts_with('[') {
        return Err(format!("http_get: bracketed IPv6 hosts are not supported: {url:?}"));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            let port: u16 = p
                .parse()
                .map_err(|_| format!("http_get: invalid port {p:?} in {url:?}"))?;
            Ok((h.to_ascii_lowercase(), Some(port), https))
        }
        Some((_, p)) => Err(format!("http_get: invalid port {p:?} in {url:?}")),
        None => Ok((authority.to_ascii_lowercase(), None, https)),
    }
}

fn host_allowed(allow: &[String], host: &str, port: Option<u16>, https: bool) -> bool {
    let effective = port.unwrap_or(if https { 443 } else { 80 });
    let with_port = format!("{host}:{effective}");
    allow
        .iter()
        .map(|a| a.to_ascii_lowercase())
        .any(|a| a == host || a == with_port)
}

/// `http_get(url) -> #{status, body, success}` gated by a static host
/// allowlist (`codemode run --allow-host <h>`, repeatable). Default-closed:
/// no flag, no network -- and a disallowed host is the same uncatchable
/// ErrorTerminated as a denylist hit, so a script can't probe hosts in a
/// try/catch loop. Fetching is delegated to `curl` with a fixed argv (no
/// shell, no config file, no redirect following -- a 3xx comes back as the
/// status itself, so a redirect can never hop to a host that was never
/// allowed) rather than embedding an HTTP+TLS stack into the binary: less
/// native surface, not more, per the boundary lesson above.
fn http_get_impl(allow: &[String], url: &str) -> Result<Map, Box<EvalAltResult>> {
    let _em_voo = marca_em_voo("http_get", url);
    let (host, port, https) = parse_http_host(url).map_err(to_err)?;
    if !host_allowed(allow, &host, port, https) {
        return Err(Box::new(EvalAltResult::ErrorTerminated(
            format!(
                "denylist:http_get refused, host '{host}' is not in the --allow-host allowlist (default-closed: pass --allow-host {host} to `codemode run` to permit it)"
            )
            .into(),
            rhai::Position::NONE,
        )));
    }

    let body_path = std::env::temp_dir().join(format!(
        "codemode-http-{}-{}.body",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let output = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "30",
            "-o",
            &body_path.to_string_lossy(),
            "-w",
            "%{http_code}",
            "--",
            url,
        ])
        .output()
        .map_err(|e| to_err(format!("http_get: failed to spawn curl: {e}")))?;

    let read_body = || -> Result<String, Box<EvalAltResult>> {
        const MAX_BODY: u64 = 10 * 1024 * 1024;
        let meta = match fs::metadata(&body_path) {
            Ok(m) => m,
            Err(_) => return Ok(String::new()),
        };
        if meta.len() > MAX_BODY {
            let _ = fs::remove_file(&body_path);
            return Err(to_err(format!(
                "http_get: response body is {} bytes, over the {MAX_BODY}-byte cap",
                meta.len()
            )));
        }
        let bytes = fs::read(&body_path).unwrap_or_default();
        let _ = fs::remove_file(&body_path);
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };

    if !output.status.success() {
        let _ = read_body();
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(to_err(format!("http_get: curl failed for {url:?}: {}", stderr.trim())));
    }

    let status: i64 = String::from_utf8_lossy(&output.stdout).trim().parse().unwrap_or(0);
    let body = read_body()?;
    let mut map = Map::new();
    map.insert("status".into(), rhai::Dynamic::from(status));
    map.insert("body".into(), body.into());
    map.insert("success".into(), (200..300).contains(&status).into());
    Ok(map)
}

/// `cwd:` das opções de run_shell/run_shell_full. Resolvido pelo sandbox,
/// então `@repo2/crates/x` e caminho absoluto dentro de uma raiz valem, e
/// qualquer coisa fora das raízes é recusada como qualquer outro caminho.
fn cwd_from_map(sandbox: &Sandbox, opts: &Map) -> Result<Option<PathBuf>, Box<EvalAltResult>> {
    match opts.get("cwd") {
        None => Ok(None),
        Some(v) => {
            let s = v.clone().into_string().map_err(|_| to_err("cwd: precisa ser string".to_string()))?;
            Ok(Some(sandbox.dir_confinado(&s).map_err(to_err)?))
        }
    }
}

fn confirm_from_map(opts: &Map) -> bool {
    opts.get("confirm").map(|d| d.as_bool().unwrap_or(false)).unwrap_or(false)
}

// ---- grep ----

/// Busca nativa. Antes desta versao o walker descia a arvore inteira pulando
/// so `.git`, lia cada arquivo como UTF-8 (binario incluido, que so falhava
/// DEPOIS de ser lido inteiro) e rodava numa thread so: no proprio repo isso
/// custava 2.590ms -- quatro vezes mais lento que sair pro shell, que era
/// exatamente o que a primitiva existia pra evitar (#28).
///
/// Agora usa o walker do ripgrep (crate `ignore`, ja no grafo via rtk):
/// respeita `.gitignore`, pula `.git/`, farejando binario pelos primeiros
/// bytes ANTES de ler o arquivo inteiro, em paralelo. A saida sai ordenada
/// por caminho de proposito -- walker paralelo devolve fora de ordem, e
/// resultado de busca precisa ser reproduzivel.
fn grep_fallback(sandbox: &Sandbox, pattern: &str, start: &std::path::Path) -> String {
    use std::io::Read;
    use std::sync::Mutex;

    let achados: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    let raiz = sandbox.root.clone();
    let alvo = pattern.to_string();

    let mut construtor = ignore::WalkBuilder::new(start);
    construtor
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .hidden(false)
        .threads(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8));

    construtor.build_parallel().run(|| {
        let achados = &achados;
        let raiz = raiz.clone();
        let alvo = alvo.clone();
        Box::new(move |resultado| {
            let Ok(entrada) = resultado else {
                return ignore::WalkState::Continue;
            };
            if entrada.file_name() == ".git" {
                return ignore::WalkState::Skip;
            }
            if !entrada.file_type().is_some_and(|t| t.is_file()) {
                return ignore::WalkState::Continue;
            }
            let caminho = entrada.path();
            let Ok(mut f) = fs::File::open(caminho) else {
                return ignore::WalkState::Continue;
            };
            // Fareja binario nos primeiros 8 KB antes de ler o resto: sem
            // isto, um .rlib de 300 MB era lido inteiro so pra ser descartado.
            let mut inicio = [0u8; 8192];
            let Ok(lidos) = f.read(&mut inicio) else {
                return ignore::WalkState::Continue;
            };
            if inicio[..lidos].contains(&0) {
                return ignore::WalkState::Continue;
            }
            let mut resto = Vec::new();
            if f.read_to_end(&mut resto).is_err() {
                return ignore::WalkState::Continue;
            }
            let mut bytes = inicio[..lidos].to_vec();
            bytes.extend_from_slice(&resto);
            let Ok(conteudo) = String::from_utf8(bytes) else {
                return ignore::WalkState::Continue;
            };
            let rel = caminho.strip_prefix(&raiz).unwrap_or(caminho).display().to_string();
            let mut locais = String::new();
            for (i, linha) in conteudo.lines().enumerate() {
                if linha.contains(&alvo) {
                    locais.push_str(&format!("{}:{}:{}\n", rel, i + 1, linha));
                }
            }
            if !locais.is_empty() {
                if let Ok(mut acc) = achados.lock() {
                    acc.push((rel, locais));
                }
            }
            ignore::WalkState::Continue
        })
    });

    let mut acc = achados.into_inner().unwrap_or_default();
    acc.sort_by(|a, b| a.0.cmp(&b.0));
    acc.into_iter().map(|(_, texto)| texto).collect()
}

/// Alinha os caminhos da saida com a FORMA do argumento: absoluto entrou,
/// absoluto sai; relativo entrou, relativo ao workdir sai.
///
/// Sem isto, o `rg` decidia sozinho -- imprimia relativo ao cwd para diretorio
/// sob o workdir e absoluto para diretorio em `--extra-root`, independente do
/// que o chamador escreveu. Mesma chamada, dois formatos, e quem consome nao
/// tem como saber qual esperar (#71).
///
/// Custou caro uma vez: uma auditoria comparando o resultado do `glob` (que
/// desde o #60 devolve absoluto para padrao absoluto) com o do `grep` reportou
/// "18 agentes sem o bloco de disciplina" quando os 18 tinham. Nenhum erro, so
/// resultado errado -- a mesma classe de falha do #60.
///
/// Linha que nao tem a forma `caminho:linha:` (stderr do rg, por exemplo) passa
/// intacta: reescrever o que nao se entende seria trocar um erro por outro.
fn alinha_caminhos(saida: &str, raiz: &std::path::Path, absoluto: bool) -> String {
    let raiz_txt = raiz.display().to_string();
    let prefixo = format!("{}/", raiz_txt.trim_end_matches('/'));
    let mut out = String::with_capacity(saida.len());
    for linha in saida.split_inclusive('\n') {
        let (corpo, quebra) = match linha.strip_suffix('\n') {
            Some(c) => (c, "\n"),
            None => (linha, ""),
        };
        let convertida = match corpo.split_once(':') {
            Some((caminho, resto)) if !caminho.is_empty() => {
                if absoluto && !caminho.starts_with('/') {
                    Some(format!("{prefixo}{caminho}:{resto}"))
                } else if !absoluto {
                    caminho
                        .strip_prefix(&prefixo)
                        .map(|rel| format!("{rel}:{resto}"))
                } else {
                    None
                }
            }
            _ => None,
        };
        match convertida {
            Some(c) => {
                out.push_str(&c);
                out.push_str(quebra);
            }
            None => out.push_str(linha),
        }
    }
    out
}

fn grep_impl(sandbox: &Sandbox, pattern: &str, path: &str) -> Result<String, Box<EvalAltResult>> {
    let resolved = sandbox.resolve(path).map_err(to_err)?;
    let absoluto = std::path::Path::new(path).is_absolute();
    let dbg = std::env::var("CODEMODE_DEBUG_GREP").is_ok();
    let t = std::time::Instant::now();
    let r = { let mut c = Command::new("rg"); c.arg("-n").arg("--no-heading").arg(pattern).arg(&resolved); exec_com_deadline(c, sandbox.cmd_timeout, "rg") };
    if dbg { eprintln!("DBG tentativa de rg: {:?} em {:.1}ms", r.as_ref().map(|_| "ok").map_err(|e| e.kind()), t.elapsed().as_secs_f64()*1000.0); }
    match r {
        Ok(output) => {
            let mut combined = String::new();
            combined.push_str(&String::from_utf8_lossy(&output.stdout));
            combined.push_str(&String::from_utf8_lossy(&output.stderr));
            Ok(alinha_caminhos(&combined, &sandbox.root, absoluto))
        }
        Err(_) => {
            let bruto = grep_fallback(sandbox, pattern, &resolved);
            Ok(alinha_caminhos(&bruto, &sandbox.root, absoluto))
        }
    }
}

// ---- glob ----

/// Prefixo literal do padrao: tudo antes do primeiro curinga. E o que o
/// chamador pediu EXPLICITAMENTE, e por isso manda mais que o .gitignore.
fn prefixo_literal(pattern: &str) -> &str {
    match pattern.find(['*', '?', '[']) {
        Some(i) => match pattern[..i].rfind('/') {
            Some(barra) => &pattern[..barra],
            None => "",
        },
        None => pattern,
    }
}

/// O caminho esta sob algo que o .gitignore exclui?
fn caminho_ignorado(raiz: &std::path::Path, alvo: &std::path::Path) -> bool {
    let Ok(gitignore) = ignore::gitignore::GitignoreBuilder::new(raiz).build() else {
        return false;
    };
    let mut atual = alvo;
    loop {
        if let Ok(rel) = atual.strip_prefix(raiz) {
            if !rel.as_os_str().is_empty()
                && gitignore.matched_path_or_any_parents(rel, atual.is_dir()).is_ignore()
            {
                return true;
            }
        }
        match atual.parent() {
            Some(p) if p.starts_with(raiz) && p != raiz => atual = p,
            _ => return false,
        }
    }
}

/// Mesma regra do `grep` (#28), e pelo mesmo motivo: o `.gitignore` governa
/// onde a gente entra SOZINHO, nunca o que foi pedido pelo nome.
///
/// Medido neste repo (3,1 GB de `target/`): `glob("**/*.rs")` devolvia 48
/// arquivos em 65ms -- 38 deles artefato de build que ninguem queria. Agora
/// devolve os 10 do codigo. Quem realmente quer o que esta ignorado pede
/// pelo nome: `glob("target/**/*.rs")` continua entrando la, porque ai a
/// escolha e explicita.
fn glob_impl(sandbox: &Sandbox, pattern: &str) -> Result<Array, Box<EvalAltResult>> {
    if pattern.contains("..") {
        return Err(to_err("glob: `..` is not allowed in patterns"));
    }

    let absoluto = std::path::Path::new(pattern).is_absolute();
    let prefixo = prefixo_literal(pattern);
    if absoluto && prefixo.is_empty() {
        return Err(to_err(format!(
            "glob: absolute pattern {pattern:?} has no literal directory to start from -- \
             anchor it (\"/dir/**/*.rs\"), or use a pattern relative to the workdir"
        )));
    }
    let inicio = if prefixo.is_empty() {
        sandbox.root.clone()
    } else {
        sandbox.resolve(prefixo).map_err(to_err)?
    };
    if !inicio.exists() {
        // Prefixo literal e diretorio que o CHAMADOR nomeou: se nao existe, o
        // provavel e typo, e devolver [] deixa o script seguir sem fazer nada
        // -- resultado errado sem sinal, a familia do #60 (#72). `read_file` de
        // arquivo inexistente erra; glob era o outlier.
        //
        // Padrao sem prefixo literal (`glob("**/*.rs")`) comeca no root, que
        // sempre existe, entao "nada casou" continua sendo [] legitimo.
        if !prefixo.is_empty() {
            return Err(to_err(format!(
                "glob: {prefixo:?} does not exist -- \
                 check the path, or use path_exists() first if it is optional"
            )));
        }
        return Ok(Array::new());
    }
    let pediu_ignorado = !prefixo.is_empty() && caminho_ignorado(&sandbox.root, &inicio);

    let padrao =
        glob::Pattern::new(pattern).map_err(|e| to_err(format!("glob: invalid pattern: {e}")))?;
    let opcoes = glob::MatchOptions { require_literal_separator: true, ..Default::default() };

    let mut construtor = ignore::WalkBuilder::new(&inicio);
    construtor
        .git_ignore(!pediu_ignorado)
        .git_global(false)
        .git_exclude(!pediu_ignorado)
        .hidden(false);

    // Padrao absoluto casa contra caminho absoluto; relativo, contra o caminho
    // relativo ao root. Sem esta distincao, `glob("/abs/*.md")` percorria o
    // diretorio certo e comparava o padrao absoluto com entrada relativa --
    // nunca casava nada e devolvia [] em silencio (#60).
    //
    // O prefixo devolvido e o que o CHAMADOR escreveu, nao o canonico: no
    // macOS `/tmp` resolve para `/private/tmp`, e devolver o canonico faria o
    // padrao do proprio chamador nao casar com o proprio resultado.
    let base = if absoluto { &inicio } else { &sandbox.root };
    let mut out: Vec<String> = Vec::new();
    for entrada in construtor.build().flatten() {
        if entrada.file_name() == ".git" {
            continue;
        }
        let Ok(rel) = entrada.path().strip_prefix(base) else { continue };
        let rel_txt = rel.to_string_lossy().to_string();
        let texto = if absoluto {
            // Prefixo que nomeia um ARQUIVO (padrao absoluto sem curinga:
            // `glob("/dir/f.md")`) faz o walker devolver so ele, e o rel sai
            // vazio. Descartar aqui devolvia [] em silencio -- a mesma falha
            // que o #60 corrigiu, sobrevivendo num canto que o #60 nao cobriu.
            if rel_txt.is_empty() {
                prefixo.to_string()
            } else {
                format!("{}/{}", prefixo.trim_end_matches('/'), rel_txt)
            }
        } else {
            if rel_txt.is_empty() {
                continue;
            }
            rel_txt
        };
        if padrao.matches_with(&texto, opcoes) {
            out.push(texto);
        }
    }
    // Walker devolve fora de ordem; resultado de glob precisa ser estavel.
    out.sort();
    Ok(out.into_iter().map(rhai::Dynamic::from).collect())
}

/// Tally de chamadas de primitiva, incrementado nos próprios pontos de
/// registro: o que a telemetria reporta é o que o engine de fato despachou,
/// não um regex adivinhando sobre o fonte (issue #11).
pub type Counter = std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, u64>>>;

pub fn new_counter() -> Counter {
    std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()))
}

/// Total de primitivas despachadas, separado do mapa por nome porque a
/// guarda de ociosidade (#18) le este numero a cada operacao de VM: pegar o
/// Mutex e somar o BTreeMap ali custava 27% do tempo de um script
/// computacional (#39).
static TOTAL_CHAMADAS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// O que está executando AGORA numa chamada nativa bloqueante.
///
/// O watchdog global mata o processo inteiro quando o deadline estoura, e até
/// o #79 a mensagem era só "script exceeded 30s timeout": quem lia não sabia
/// qual comando travou. Uma das 5 falhas de uso real medidas no #59 foi
/// exatamente isso -- um script de diagnóstico com quatro `run_shell_full`
/// (docker, ls, gh api) morreu em exit 124 sem dizer qual deles pendurou, e a
/// execução inteira virou lixo.
static EM_VOO: Mutex<Option<String>> = Mutex::new(None);

/// Guarda RAII: limpa mesmo se a chamada nativa retornar por erro.
pub struct MarcaEmVoo;

impl Drop for MarcaEmVoo {
    fn drop(&mut self) {
        if let Ok(mut v) = EM_VOO.lock() {
            *v = None;
        }
    }
}

pub fn marca_em_voo(primitiva: &str, arg: &str) -> MarcaEmVoo {
    // Trunca: a mensagem serve para identificar, não para reproduzir.
    let arg = if arg.chars().count() > 70 {
        let corte: String = arg.chars().take(67).collect();
        format!("{corte}...")
    } else {
        arg.to_string()
    };
    if let Ok(mut v) = EM_VOO.lock() {
        *v = Some(format!("{primitiva}({arg:?})"));
    }
    MarcaEmVoo
}

pub fn em_voo() -> Option<String> {
    EM_VOO.lock().ok().and_then(|v| v.clone())
}

/// Quantas vezes cada VERBO de shell foi executado -- `git`, `cargo`, `make`.
///
/// Só a primeira palavra, e só o basename dela. É o que responde "qual comando
/// mais rodamos, e qual merece virar primitiva nativa?" sem carregar argumento
/// nenhum: `git status` vira `git`, e `sh -c "curl -H Authorization: ..."` vira
/// `sh`. Sem isto o `runs.jsonl` sabia que houve 6 `run_shell` e nada sobre o
/// que eles rodaram -- por isso o `read_files` do #63 foi escolhido por
/// intuição, e a medição depois mostrou que só paga acima de 400 arquivos (#82).
///
/// A regra de privacidade da telemetria continua valendo: metadado, nunca
/// conteúdo. Primeira palavra é metadado; argumento não é.
static VERBOS_SHELL: Mutex<std::collections::BTreeMap<String, u64>> = Mutex::new(std::collections::BTreeMap::new());

fn conta_verbo(cmd: &str) {
    let Some(primeira) = cmd.split_whitespace().next() else { return };
    // Basename: `/usr/local/bin/foo` vira `foo`. O caminho diria onde as
    // coisas estão instaladas, que é mais do que a pergunta precisa.
    let verbo = primeira.rsplit('/').next().unwrap_or(primeira);
    if verbo.is_empty() {
        return;
    }
    if let Ok(mut m) = VERBOS_SHELL.lock() {
        *m.entry(verbo.to_string()).or_insert(0) += 1;
    }
}

pub fn verbos_shell() -> std::collections::BTreeMap<String, u64> {
    VERBOS_SHELL.lock().map(|m| m.clone()).unwrap_or_default()
}

pub fn total_chamadas() -> u64 {
    TOTAL_CHAMADAS.load(std::sync::atomic::Ordering::Relaxed)
}

fn bump(c: &Counter, nome: &str) {
    bump_n(c, nome, 1);
}

/// Uma chamada que faz N operacoes conta N. `read_files` de 200 arquivos
/// substituiu 200 tool-calls, nao uma -- contar 1 faria o script parecer nao
/// ter colapsado nada, justamente o numero que o #59 existe para acertar.
fn bump_n(c: &Counter, nome: &str, n: u64) {
    TOTAL_CHAMADAS.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut m) = c.lock() {
        *m.entry(nome.to_string()).or_insert(0) += n;
    }
}

// ---------------------------------------------------------------------------
// Buraco de stdlib (#14). Cada uma destas saiu de uma falha real
// `Function not found` -- o custo de não existir é a execução inteira
// jogada fora mais um round-trip de LLM pra rediagnosticar.
// ---------------------------------------------------------------------------

fn dyn_to_json(d: &rhai::Dynamic) -> serde_json::Value {
    use serde_json::Value;
    if d.is_unit() {
        return Value::Null;
    }
    if let Some(b) = d.clone().try_cast::<bool>() {
        return Value::Bool(b);
    }
    if let Some(i) = d.clone().try_cast::<i64>() {
        return Value::from(i);
    }
    if let Some(f) = d.clone().try_cast::<f64>() {
        return serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null);
    }
    if let Some(s) = d.clone().try_cast::<String>() {
        return Value::String(s);
    }
    if let Some(a) = d.clone().try_cast::<Array>() {
        return Value::Array(a.iter().map(dyn_to_json).collect());
    }
    if let Some(m) = d.clone().try_cast::<Map>() {
        return Value::Object(m.iter().map(|(k, v)| (k.to_string(), dyn_to_json(v))).collect());
    }
    Value::String(d.to_string())
}

fn json_to_dyn(v: &serde_json::Value) -> rhai::Dynamic {
    use serde_json::Value;
    match v {
        Value::Null => rhai::Dynamic::UNIT,
        Value::Bool(b) => (*b).into(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.into()
            } else {
                n.as_f64().unwrap_or(0.0).into()
            }
        }
        Value::String(s) => s.clone().into(),
        Value::Array(a) => {
            let arr: Array = a.iter().map(json_to_dyn).collect();
            arr.into()
        }
        Value::Object(o) => {
            let mut m = Map::new();
            for (k, val) in o {
                m.insert(k.as_str().into(), json_to_dyn(val));
            }
            m.into()
        }
    }
}

fn path_exists_impl(sandbox: &Sandbox, path: &str) -> Result<bool, Box<EvalAltResult>> {
    let p = sandbox.resolve(path).map_err(to_err)?;
    Ok(p.exists())
}

/// Executa um `Command` com deadline e heartbeat (#18).
///
/// Substitui `Command::output()`, que espera para sempre: era isso que
/// obrigava a regra "suíte de teste fica fora do script" e quebrava todo
/// fluxo de verificação em duas tool-calls. A espera é um poll com backoff
/// exponencial (200µs até 20ms) para não somar latência a comando rápido --
/// as duas pontas dos pipes são drenadas em threads, senão um comando
/// falante encheria o buffer e travaria antes do deadline.
/// Comandos rodando em paralelo neste processo (#45).
static EM_PARALELO: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct GuardaParalelo;

impl Drop for GuardaParalelo {
    fn drop(&mut self) {
        EM_PARALELO.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

fn exec_com_deadline(
    mut c: Command,
    timeout: u64,
    rotulo: &str,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    // Sem deadline não há o que vigiar: volta ao caminho blocante, que é o
    // mais barato (medido: a vigilância custa ~0,37ms por run_shell).
    if timeout == 0 {
        return c.output();
    }

    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let inicio = Instant::now();
    let limite = Some(Duration::from_secs(timeout));

    // Fase rápida: a maioria dos comandos termina em poucos ms. Enquanto
    // isso não passar, só cedemos a CPU -- sem dormir (a granularidade real
    // do sleep no macOS é ~1ms, mais do que o comando inteiro costuma
    // custar) e sem gastar duas threads de leitura. Medido em três
    // `run_shell("true")`: 8,0ms antes do deadline existir, 12,3ms com poll
    // dormindo e threads sempre, 8,6ms assim.
    // Com N comandos concorrentes seriam N threads girando e disputando CPU
    // com os proprios comandos: sob paralelismo a janela encolhe (#45).
    let janela_rapida = if EM_PARALELO.load(std::sync::atomic::Ordering::Relaxed) > 0 {
        Duration::from_micros(500)
    } else {
        Duration::from_millis(8)
    };
    while inicio.elapsed() < janela_rapida {
        if let Some(status) = child.try_wait()? {
            let mut so = Vec::new();
            let mut se = Vec::new();
            if let Some(s) = child.stdout.as_mut() {
                let _ = s.read_to_end(&mut so);
            }
            if let Some(s) = child.stderr.as_mut() {
                let _ = s.read_to_end(&mut se);
            }
            return Ok(std::process::Output { status, stdout: so, stderr: se });
        }
        std::thread::yield_now();
    }

    // Comando demorado: agora sim vale a pena drenar os pipes em threads --
    // sem isso um comando falante enche o buffer do pipe e trava antes do
    // deadline -- e passar a dormir entre as checagens.
    let mut saida = child.stdout.take();
    let mut erro = child.stderr.take();
    let h_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = saida.as_mut() {
            let _ = s.read_to_end(&mut b);
        }
        b
    });
    let h_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = erro.as_mut() {
            let _ = s.read_to_end(&mut b);
        }
        b
    });

    let mut proximo_beat = Duration::from_secs(10);
    let mut nap = Duration::from_micros(250);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if let Some(d) = limite {
            if inicio.elapsed() >= d {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("comando excedeu {timeout}s e foi morto: {}", corta(rotulo, 120)),
                ));
            }
        }
        if inicio.elapsed() >= proximo_beat {
            eprintln!(
                "codemode: ainda rodando ({}s): {}",
                inicio.elapsed().as_secs(),
                corta(rotulo, 80)
            );
            proximo_beat += Duration::from_secs(10);
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(20));
    };

    Ok(std::process::Output {
        status,
        stdout: h_out.join().unwrap_or_default(),
        stderr: h_err.join().unwrap_or_default(),
    })
}

fn corta(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(n).collect::<String>())
    }
}

/// `parallel_shell` (#19): N comandos de shell concorrentes, ordem
/// preservada. 49 dos 129 scripts inline medidos tinham laço serial de
/// subprocesso -- somar latência à toa é o que mais empurra script contra o
/// deadline. Closure do Rhai não atravessa thread com o modelo de execução
/// atual, então a forma é uma lista de comandos, não um `parallel(itens,
/// |x| ...)` genérico.
fn parallel_shell_impl(sandbox: &Sandbox, cmds: Array) -> Result<Array, Box<EvalAltResult>> {
    // Cada item é uma string (roda na raiz primária, como sempre) OU um mapa
    // `#{cmd, cwd}`. O mapa existe pro caso que domina o trabalho aqui: o
    // mesmo comando em N repositórios. Sem cwd por item, um fan-out
    // multi-repo tinha que virar N chamadas seriais -- e 53% do tempo de
    // execução medido está justamente em cadeias de 3+ shells em série.
    let mut lista: Vec<String> = Vec::with_capacity(cmds.len());
    let mut dirs: Vec<Option<PathBuf>> = Vec::with_capacity(cmds.len());
    for item in cmds.iter() {
        if let Some(m) = item.read_lock::<Map>() {
            let cmd = m
                .get("cmd")
                .ok_or_else(|| to_err("parallel_shell: item em mapa precisa de `cmd`".to_string()))?
                .clone()
                .into_string()
                .map_err(|_| to_err("parallel_shell: `cmd` precisa ser string".to_string()))?;
            let dir = match m.get("cwd") {
                None => None,
                Some(v) => {
                    let s = v.clone().into_string().map_err(|_| {
                        to_err("parallel_shell: `cwd` precisa ser string".to_string())
                    })?;
                    Some(sandbox.dir_confinado(&s).map_err(to_err)?)
                }
            };
            lista.push(cmd);
            dirs.push(dir);
        } else {
            lista.push(item.to_string());
            dirs.push(None);
        }
    }

    // Denylist antes de despachar: uma recusa não pode ficar escondida
    // dentro de uma thread e virar erro capturável.
    for cmd in &lista {
        if let Some(rule) = denylist::check(cmd) {
            return Err(Box::new(EvalAltResult::ErrorTerminated(
                format!("denylist:parallel_shell refused, command matches denylist rule '{rule}'")
                    .into(),
                rhai::Position::NONE,
            )));
        }
    }

    let limite = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).max(1);
    let mut saida = Array::new();
    EM_PARALELO.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _guarda = GuardaParalelo;
    let pares: Vec<(&String, &Option<PathBuf>)> = lista.iter().zip(dirs.iter()).collect();
    for bloco in pares.chunks(limite) {
        let mut parciais: Vec<Result<Map, String>> = Vec::with_capacity(bloco.len());
        std::thread::scope(|escopo| {
            let handles: Vec<_> = bloco
                .iter()
                .map(|(cmd, dir)| {
                    escopo.spawn(move || {
                        run_shell_full_impl(sandbox, cmd, false, dir.as_deref())
                            .map_err(|e| e.to_string())
                    })
                })
                .collect();
            for h in handles {
                parciais.push(h.join().unwrap_or_else(|_| Err("thread do parallel_shell morreu".into())));
            }
        });
        for p in parciais {
            match p {
                Ok(m) => saida.push(m.into()),
                Err(e) => return Err(to_err(e)),
            }
        }
    }
    Ok(saida)
}

/// `replace_all_in_glob` (#3): a troca em lote que o mix real pedia -- 27
/// dos 386 usos medidos eram `edit_file`, quase sempre a mesma edição
/// repetida arquivo a arquivo. Devolve os caminhos tocados, e cada escrita
/// passa pela mesma guarda de encolhimento do `write_file`.
fn replace_all_in_glob_impl(
    sandbox: &Sandbox,
    padrao: &str,
    velho: &str,
    novo: &str,
) -> Result<Array, Box<EvalAltResult>> {
    if velho.is_empty() {
        return Err(to_err("replace_all_in_glob: o texto a substituir não pode ser vazio"));
    }
    let alvos = glob_impl(sandbox, padrao)?;
    let mut tocados = Array::new();
    for alvo in alvos {
        let caminho = alvo.to_string();
        let atual = match read_file_impl(sandbox, &caminho) {
            Ok(c) => c,
            // Binário ou ilegível: não é erro do lote, só não se aplica.
            Err(_) => continue,
        };
        if !atual.contains(velho) {
            continue;
        }
        let novo_conteudo = atual.replace(velho, novo);
        if sandbox.dry {
            eprintln!("codemode: [dry-run] replace_all_in_glob -> {caminho}");
        } else {
            write_file_guarded(sandbox, &caminho, &novo_conteudo)?;
        }
        tocados.push(caminho.into());
    }
    Ok(tocados)
}

/// `Engine::new()` registra o StandardPackage inteiro, e isso custava
/// 0,65-0,89ms em TODA execução -- mais do que muitos scripts inteiros.
/// Aqui entram só os pacotes que um script de codemode usa; ficam de fora o
/// de blob (binário) e o de depuração. O teste
/// `vocabulario_rhai_continua_completo` é o contrato desta escolha (#41).
pub fn nova_engine() -> Engine {
    use rhai::packages::Package;
    let mut e = Engine::new_raw();
    rhai::packages::LanguageCorePackage::new().register_into_engine(&mut e);
    rhai::packages::ArithmeticPackage::new().register_into_engine(&mut e);
    rhai::packages::LogicPackage::new().register_into_engine(&mut e);
    rhai::packages::BasicStringPackage::new().register_into_engine(&mut e);
    rhai::packages::MoreStringPackage::new().register_into_engine(&mut e);
    rhai::packages::BasicIteratorPackage::new().register_into_engine(&mut e);
    rhai::packages::BasicFnPackage::new().register_into_engine(&mut e);
    rhai::packages::BasicArrayPackage::new().register_into_engine(&mut e);
    rhai::packages::BasicMapPackage::new().register_into_engine(&mut e);
    rhai::packages::BasicMathPackage::new().register_into_engine(&mut e);
    rhai::packages::BasicTimePackage::new().register_into_engine(&mut e);
    // `Engine::new()` faz isto por baixo; `new_raw()` não.
    e.on_print(|texto| println!("{texto}"));
    e.on_debug(|texto, origem, pos| match origem {
        Some(o) => eprintln!("{o} @ {pos:?} | {texto}"),
        None => eprintln!("{pos:?} | {texto}"),
    });
    e
}

pub fn register(engine: &mut Engine, sandbox: Sandbox, allow_hosts: Vec<String>, counter: Counter) {
    {
        let allow = allow_hosts;
        let ct = counter.clone();
        engine.register_fn("http_get", move |url: &str| -> Result<Map, Box<EvalAltResult>> {
            bump(&ct, "http_get");
            http_get_impl(&allow, url)
        });
    }

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("read_file", move |path: &str| -> Result<String, Box<EvalAltResult>> {
        bump(&ct, "read_file");
        read_file_impl(&sb, path)
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("read_file_opt", move |path: &str| -> Map {
        bump(&ct, "read_file_opt");
        read_file_opt_impl(&sb, path)
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("read_files_safe", move |caminhos: Array| -> Map {
        bump_n(&ct, "read_files_safe", caminhos.len() as u64);
        read_files_safe_impl(&sb, caminhos)
    });

    // `read_files(lista)` e `read_files(lista, #{lines: "i-j"})` -- leitura em
    // paralelo, sem closure atravessando thread (#63).
    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("read_files", move |caminhos: Array| -> Result<Map, Box<EvalAltResult>> {
        bump_n(&ct, "read_files", caminhos.len() as u64);
        read_files_impl(&sb, caminhos, None)
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn(
        "read_files",
        move |caminhos: Array, opcoes: rhai::Map| -> Result<Map, Box<EvalAltResult>> {
            bump_n(&ct, "read_files", caminhos.len() as u64);
            let Some(spec) = opcoes.get("lines") else {
                return Err(to_err(
                    "read_files: second argument takes #{lines: \"120-180\"} -- no other key is supported",
                ));
            };
            let spec = spec.to_string();
            read_files_impl(&sb, caminhos, Some(&spec))
        },
    );

    // `read_file(caminho, #{lines: "120-180"})` -- mesma primitiva, mesma
    // contagem na telemetria: e a MESMA operacao, so que sem pagar o arquivo
    // inteiro para olhar um trecho (#61).
    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn(
        "read_file",
        move |path: &str, opcoes: rhai::Map| -> Result<String, Box<EvalAltResult>> {
            bump(&ct, "read_file");
            let Some(spec) = opcoes.get("lines") else {
                return Err(to_err(
                    "read_file: second argument takes #{lines: \"120-180\"} -- no other key is supported",
                ));
            };
            read_file_faixa(&sb, path, &spec.to_string())
        },
    );

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("write_file", move |path: &str, content: &str| -> Result<(), Box<EvalAltResult>> {
        bump(&ct, "write_file");
        write_file_guarded(&sb, path, content)
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("write_file_force", move |path: &str, content: &str| -> Result<(), Box<EvalAltResult>> {
        bump(&ct, "write_file_force");
        write_file_impl(&sb, path, content)
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("append_file", move |path: &str, content: &str| -> Result<(), Box<EvalAltResult>> {
        bump(&ct, "append_file");
        append_file_impl(&sb, path, content)
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn(
        "edit_file",
        move |path: &str, old: &str, new: &str| -> Result<(), Box<EvalAltResult>> {
        bump(&ct, "edit_file");
            edit_file_impl(&sb, path, old, new)
        },
    );

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("run_shell", move |cmd: &str| -> Result<String, Box<EvalAltResult>> {
        bump(&ct, "run_shell");
        run_shell_impl(&sb, cmd, false, None)
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("run_shell", move |cmd: &str, opts: Map| -> Result<String, Box<EvalAltResult>> {
        bump(&ct, "run_shell");
        let cwd = cwd_from_map(&sb, &opts)?;
        run_shell_impl(&sb, cmd, confirm_from_map(&opts), cwd.as_deref())
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("run_shell_full", move |cmd: &str| -> Result<Map, Box<EvalAltResult>> {
        bump(&ct, "run_shell_full");
        run_shell_full_impl(&sb, cmd, false, None)
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("run_shell_full", move |cmd: &str, opts: Map| -> Result<Map, Box<EvalAltResult>> {
        bump(&ct, "run_shell_full");
        let cwd = cwd_from_map(&sb, &opts)?;
        run_shell_full_impl(&sb, cmd, confirm_from_map(&opts), cwd.as_deref())
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("run_shell_confirmed", move |cmd: &str| -> Result<String, Box<EvalAltResult>> {
        bump(&ct, "run_shell_confirmed");
        run_shell_impl(&sb, cmd, true, None)
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("grep", move |pattern: &str| -> Result<String, Box<EvalAltResult>> {
        bump(&ct, "grep");
        grep_impl(&sb, pattern, ".")
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("grep", move |pattern: &str, path: &str| -> Result<String, Box<EvalAltResult>> {
        bump(&ct, "grep");
        grep_impl(&sb, pattern, path)
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("glob", move |pattern: &str| -> Result<Array, Box<EvalAltResult>> {
        bump(&ct, "glob");
        glob_impl(&sb, pattern)
    });


    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("parallel_shell", move |cmds: Array| -> Result<Array, Box<EvalAltResult>> {
        // Conta UMA por comando, não uma pela chamada. Um fan-out de 12
        // comandos evitou 12 tool-calls; contar 1 fazia `calls_avoided`
        // dizer ZERO e ainda jogava a execução no bucket de "1 primitiva =
        // desperdício" -- ou seja, a métrica punia exatamente a forma mais
        // rápida de fazer o trabalho.
        bump_n(&ct, "parallel_shell", cmds.len().max(1) as u64);
        parallel_shell_impl(&sb, cmds)
    });

    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn(
        "replace_all_in_glob",
        move |padrao: &str, velho: &str, novo: &str| -> Result<Array, Box<EvalAltResult>> {
            bump(&ct, "replace_all_in_glob");
            replace_all_in_glob_impl(&sb, padrao, velho, novo)
        },
    );

    // --- stdlib (#14) ---
    engine.register_fn("join", |a: Array, sep: &str| -> String {
        a.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(sep)
    });
    engine.register_fn("lines", |s: &str| -> Array {
        s.lines().map(|l| rhai::Dynamic::from(l.to_string())).collect()
    });
    engine.register_fn("trimmed", |s: &str| -> String { s.trim().to_string() });
    engine.register_fn("to_json", |d: rhai::Dynamic| -> String {
        serde_json::to_string(&dyn_to_json(&d)).unwrap_or_else(|_| "null".into())
    });
    engine.register_fn("from_json", |s: &str| -> Result<rhai::Dynamic, Box<EvalAltResult>> {
        match serde_json::from_str::<serde_json::Value>(s) {
            Ok(v) => Ok(json_to_dyn(&v)),
            Err(e) => Err(to_err(format!("from_json: JSON inválido: {e}"))),
        }
    });
    engine.register_fn("basename", |p: &str| -> String {
        std::path::Path::new(p).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
    });
    engine.register_fn("dirname", |p: &str| -> String {
        std::path::Path::new(p).parent().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
    });
    let sb = sandbox.clone();
    let ct = counter.clone();
    engine.register_fn("path_exists", move |path: &str| -> Result<bool, Box<EvalAltResult>> {
        bump(&ct, "path_exists");
        path_exists_impl(&sb, path)
    });

    // Rhai's own `replace` MUTATES the string in place and returns unit, so
    // `let novo = velho.replace(a, b)` silently binds `()` -- and `() + texto`
    // is just `texto`. That is exactly how a batch script wiped 70 files on
    // 2026-08-19: the read worked, the assembly evaluated to the new block
    // alone, and the write replaced every file with it. Rather than only
    // guarding the write, give scripts the non-mutating form they were
    // reaching for.
    engine.register_fn("replaced", |s: &str, old: &str, new: &str| -> String {
        s.replace(old, new)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox() -> Sandbox {
        Sandbox::new(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    /// The precise regression check for the bug caught before it shipped:
    /// `git log` with a flag the in-process filter doesn't understand
    /// (`--graph`) must return `None` from the routing function itself.
    #[test]
    fn try_in_process_filter_falls_through_on_extra_git_log_flags() {
        let sb = sandbox();
        let words = vec!["git".to_string(), "log".to_string(), "--graph".to_string()];
        assert!(try_in_process_filter(&words, &sb).is_none());
    }

    #[test]
    fn try_in_process_filter_handles_bare_git_log_diff_status() {
        let sb = sandbox();
        for words in [
            vec!["git".to_string(), "log".to_string()],
            vec!["git".to_string(), "diff".to_string()],
            vec!["git".to_string(), "status".to_string()],
        ] {
            assert!(
                try_in_process_filter(&words, &sb).is_some(),
                "expected {words:?} to be handled in-process"
            );
        }
    }

    #[test]
    fn try_in_process_filter_handles_git_log_with_bare_limit() {
        let sb = sandbox();
        let words = vec!["git".to_string(), "log".to_string(), "-5".to_string()];
        assert!(try_in_process_filter(&words, &sb).is_some());
    }

    #[test]
    fn try_in_process_filter_ignores_unrelated_commands() {
        let sb = sandbox();
        let words = vec!["ls".to_string(), "-la".to_string()];
        assert!(try_in_process_filter(&words, &sb).is_none());
    }

    #[test]
    fn try_in_process_filter_handles_gh_pr_diff_with_extra_args() {
        let sb = sandbox();
        let words = vec![
            "gh".to_string(),
            "pr".to_string(),
            "diff".to_string(),
            "77".to_string(),
            "--repo".to_string(),
            "owner/repo".to_string(),
        ];
        assert!(try_in_process_filter(&words, &sb).is_some());
    }

    #[test]
    fn try_in_process_filter_ignores_other_gh_subcommands() {
        let sb = sandbox();
        let words = vec!["gh".to_string(), "pr".to_string(), "view".to_string()];
        assert!(try_in_process_filter(&words, &sb).is_none());
    }

    #[test]
    fn try_in_process_filter_handles_npx() {
        let sb = sandbox();
        let words = vec!["npx".to_string(), "--version".to_string()];
        assert!(try_in_process_filter(&words, &sb).is_some());
    }

    #[test]
    fn find_and_grep_are_worth_routing_but_not_in_process() {
        // find/grep get the rtk-binary tier (RTK_WORTH_ROUTING), not an
        // in-process filter -- rtk's find/grep are full reimplementations
        // (own traversal/search engine), not simple &str -> String
        // functions like cargo_test/git/gh's filters. This test locks in
        // that split: routed, but via try_in_process_filter returning None
        // so the caller falls through to spawning `rtk`.
        let sb = sandbox();
        assert!(try_in_process_filter(&["find".to_string(), ".".to_string()], &sb).is_none());
        assert!(try_in_process_filter(&["grep".to_string(), "foo".to_string()], &sb).is_none());
        assert!(RTK_WORTH_ROUTING.contains(&"find"));
        assert!(RTK_WORTH_ROUTING.contains(&"grep"));
    }

    /// `pnpm test`/`pnpm run x`/`npm test`/`npm run x` are in-process now
    /// (rtk::filters::pnpm_run) -- but pnpm's OTHER subcommands
    /// (list/install/outdated) must still fall through to the rtk binary,
    /// which has real handlers for exactly those. Same contract as the git
    /// arms: None means "next tier", never "raw".
    #[test]
    fn try_in_process_filter_handles_pnpm_npm_test_and_run() {
        let sb = sandbox();
        // `npm run` with no script name exits non-zero but still produces
        // output -- a valid in-process match either way. Using npm (always
        // installed) rather than pnpm keeps this test machine-portable.
        let words = vec!["npm".to_string(), "run".to_string()];
        assert!(try_in_process_filter(&words, &sb).is_some());
        // Other pnpm subcommands stay on the rtk-binary tier.
        let words = vec!["pnpm".to_string(), "install".to_string()];
        assert!(try_in_process_filter(&words, &sb).is_none());
        let words = vec!["pnpm".to_string(), "list".to_string()];
        assert!(try_in_process_filter(&words, &sb).is_none());
    }

    /// Every make invocation is in-process -- the rtk binary has no make
    /// handler at all (thurionapp/rtk#3), so falling through to it would
    /// pay the spawn tax for a zero-filter passthrough.
    #[test]
    fn try_in_process_filter_handles_make() {
        let sb = sandbox();
        // -qp never runs a real target: prints the database and exits.
        let words = vec!["make".to_string(), "-qp".to_string()];
        assert!(try_in_process_filter(&words, &sb).is_some());
        assert!(RTK_WORTH_ROUTING.contains(&"make"));
    }

    /// The exact re-benchmark regression: `grep -c` (and any -l/-L/-o/-q
    /// shape) is a guaranteed rtk passthrough -- must run raw, not pay the
    /// rtk spawn. Plain content-matching grep still routes.
    #[test]
    fn grep_format_flag_shapes_run_raw_not_routed() {
        let w = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert!(grep_shape_rtk_would_passthrough(&w("grep -c VERSION= b.conf")));
        assert!(grep_shape_rtk_would_passthrough(&w("grep -rl pattern src/")));
        assert!(grep_shape_rtk_would_passthrough(&w("grep --files-with-matches x .")));
        assert!(!grep_shape_rtk_would_passthrough(&w("grep -rn pattern src/")));
        assert!(!grep_shape_rtk_would_passthrough(&w("grep pattern file.txt")));
        // Long flags that merely CONTAIN the letters must not false-positive.
        assert!(!grep_shape_rtk_would_passthrough(&w("grep --color=never pat f")));
        assert!(!grep_shape_rtk_would_passthrough(&w("find . -name x")));
    }

    #[test]
    fn parse_http_host_is_strict() {
        assert_eq!(parse_http_host("https://api.github.com/repos").unwrap(), ("api.github.com".into(), None, true));
        assert_eq!(parse_http_host("http://127.0.0.1:8080/x").unwrap(), ("127.0.0.1".into(), Some(8080), false));
        assert!(parse_http_host("ftp://x.com/").is_err());
        assert!(parse_http_host("file:///etc/passwd").is_err());
        assert!(parse_http_host("https://user@evil.com/").is_err());
        assert!(parse_http_host("https://[::1]:80/").is_err());
        assert!(parse_http_host("https:///path").is_err());
        assert!(parse_http_host("https://h:99999/").is_err());
    }

    #[test]
    fn host_allowed_matches_host_and_optional_port() {
        let allow = vec!["API.GitHub.com".to_string(), "127.0.0.1:8080".to_string()];
        assert!(host_allowed(&allow, "api.github.com", None, true));
        assert!(host_allowed(&allow, "api.github.com", Some(9999), true));
        assert!(host_allowed(&allow, "127.0.0.1", Some(8080), false));
        assert!(!host_allowed(&allow, "127.0.0.1", Some(8081), false));
        assert!(!host_allowed(&allow, "evil.com", None, true));
        assert!(!host_allowed(&[], "api.github.com", None, true));
    }

    #[test]
    fn ls_is_worth_routing_but_not_in_process() {
        // rtk HAS a real ls handler (78.3% avg savings in its own global
        // history) -- rtk-binary tier, same split as find/grep.
        let sb = sandbox();
        assert!(try_in_process_filter(&["ls".to_string(), "-la".to_string()], &sb).is_none());
        assert!(RTK_WORTH_ROUTING.contains(&"ls"));
    }

    #[test]
    fn try_in_process_filter_ignores_bare_npx() {
        // Bare "npx" with no tool name isn't a real invocation -- don't
        // spawn it, fall through like any other non-match.
        let sb = sandbox();
        let words = vec!["npx".to_string()];
        assert!(try_in_process_filter(&words, &sb).is_none());
    }

    #[test]
    fn unwrap_shell_cmd_unwraps_cd_env_and_rtk() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let sb = Sandbox::new(dir.path()).unwrap();

        let u = unwrap_shell_cmd("cd sub && RUST_LOG=debug rtk cargo test --lib", &sb, None).unwrap();
        assert_eq!(u.cwd.as_deref(), Some(sb.resolve("sub").unwrap().as_path()));
        assert_eq!(u.envs, vec![("RUST_LOG".to_string(), "debug".to_string())]);
        assert!(u.had_rtk);
        assert_eq!(u.words, vec!["cargo", "test", "--lib"]);

        // Does not unwrap actual pipelines or rtk meta-subcommands
        assert!(unwrap_shell_cmd("cd sub && git status | head -5", &sb, None).is_none());
        let g = unwrap_shell_cmd("rtk gain", &sb, None).unwrap();
        assert!(!g.had_rtk);
        assert_eq!(g.words, vec!["rtk", "gain"]);
    }

    #[test]
    fn try_comando_nativo_handles_sed_head_tail() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "l1\nl2\nl3\nl4\nl5\n").unwrap();
        let sb = Sandbox::new(dir.path()).unwrap();

        let sed = try_comando_nativo(
            &["sed".into(), "-n".into(), "2,4p".into(), "f.txt".into()],
            &sb,
        )
        .unwrap()
        .unwrap();
        assert_eq!(sed, "l2\nl3\nl4\n");

        let tail = try_comando_nativo(
            &["tail".into(), "-n".into(), "2".into(), "f.txt".into()],
            &sb,
        )
        .unwrap()
        .unwrap();
        assert_eq!(tail, "l4\nl5\n");

        let head = try_comando_nativo(
            &["head".into(), "-2".into(), "f.txt".into()],
            &sb,
        )
        .unwrap()
        .unwrap();
        assert_eq!(head, "l1\nl2\n");
    }

    #[test]
    fn try_in_process_grep_groups_and_caps() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\nneedle one\nneedle two\n").unwrap();
        let sb = Sandbox::new(dir.path()).unwrap();

        let out = try_in_process_filter(
            &["grep".into(), "-rn".into(), "needle".into(), ".".into()],
            &sb,
        )
        .unwrap()
        .unwrap();
        assert!(out.contains("a.txt:"), "{out}");
        assert!(out.contains("2: needle one"), "{out}");
        assert!(out.contains("3: needle two"), "{out}");
    }

    #[test]
    fn filter_cargo_build_output_strips_compiling_noise() {
        let raw = "   Compiling foo v0.1.0\n   Checking bar v0.1.0\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.42s\n";
        let out = filter_cargo_build_output(raw);
        assert!(!out.contains("Compiling"));
        assert!(out.contains("Finished"));
    }

    #[test]
    fn parse_and_and_chain_strips_rtk_per_segment_and_short_circuits() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let sb = Sandbox::new(dir.path()).unwrap();

        let steps = parse_and_and_chain(
            "cd sub && rtk echo one && rtk echo two",
            &sb,
            None,
        )
        .unwrap();
        assert_eq!(steps.len(), 3);
        let (out, code) = run_and_and_chain(steps, &sb, &sb.root, "test").unwrap();
        assert_eq!(code, 0);
        assert_eq!(out, "one\ntwo\n");

        // Short-circuits on non-zero exit
        let steps_fail = parse_and_and_chain(
            "rtk echo before && false && rtk echo after",
            &sb,
            None,
        )
        .unwrap();
        let (out_fail, code_fail) = run_and_and_chain(steps_fail, &sb, &sb.root, "test").unwrap();
        assert_ne!(code_fail, 0);
        assert!(out_fail.contains("before"));
        assert!(!out_fail.contains("after"));
    }

    #[test]
    fn filter_build_progress_collapses_xmake_noise_and_keeps_failures() {
        let ok_raw = "[ 45%]: compiling.release src/a.cpp\n[ 93%]: compiling.release src/b.cpp\n[100%]: linking.release app\n[100%]: build ok!\n";
        let ok_out = filter_build_progress(ok_raw, true);
        assert!(!ok_out.contains("compiling.release"));
        assert!(!ok_out.contains("linking.release"));
        assert_eq!(ok_out, "build ok\n");

        let fail_raw = "[ 50%]: compiling.release src/a.cpp\nsrc/a.cpp:12:5: error: undeclared identifier\nFAILED: test_suite expected 1 got 2\n";
        let fail_out = filter_build_progress(fail_raw, false);
        assert!(!fail_out.contains("[ 50%]:"));
        assert!(fail_out.contains("error: undeclared identifier"));
        assert!(fail_out.contains("FAILED: test_suite expected 1 got 2"));
    }
}
