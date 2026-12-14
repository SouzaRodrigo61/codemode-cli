//! Liga (e desliga) os hooks deste binário no `settings.json` do host.
//!
//! Mora aqui, e não no `install.sh`, por uma razão prática: mexer em JSON
//! de terceiro em bash exige `jq`, que não está garantido em máquina
//! nenhuma -- e o binário já carrega `serde_json`, além de poder testar o
//! resultado. O instalador só chama.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// Marca do que é nosso dentro do settings do host. Não é comentário
/// (JSON não tem) nem chave extra (o host validaria): é o próprio comando,
/// que sempre contém isto. Serve para reconhecer na reinstalação e para
/// remover na desinstalação sem tocar em hook de mais ninguém.
#[cfg(test)]
const MARCA: &str = "hook claude";

pub fn caminho_settings() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(dir).join("settings.json");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".claude").join("settings.json")
}

pub fn caminho_codex() -> PathBuf {
    if let Some(dir) = std::env::var_os("CODEX_HOME") {
        return PathBuf::from(dir).join("hooks.json");
    }
    home().join(".codex").join("hooks.json")
}

pub fn caminho_grok() -> PathBuf {
    home().join(".grok").join("settings.json")
}

pub fn caminho_opencode() -> PathBuf {
    home().join(".config").join("opencode").join("plugins").join("codemode.js")
}

fn e_nosso_com(cmd: &str, marca: &str) -> bool {
    cmd.contains(marca) && cmd.contains("codemode")
}

#[cfg(test)]
fn e_nosso(cmd: &str) -> bool {
    e_nosso_com(cmd, MARCA)
}

fn grupos_mut<'a>(raiz: &'a mut Map<String, Value>, evento: &str) -> &'a mut Vec<Value> {
    raiz.entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("hooks precisa ser objeto")
        .entry(evento)
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .expect("evento precisa ser lista")
}

fn comando_de(g: &Value) -> Option<&str> {
    g.get("hooks")?.as_array()?.first()?.get("command")?.as_str()
}

fn garante_com(
    raiz: &mut Map<String, Value>,
    evento: &str,
    novo: &str,
    sobrescreve: bool,
    marca: &str,
    matcher: &str,
) -> &'static str {
    let grupos = grupos_mut(raiz, evento);
    for g in grupos.iter_mut() {
        let Some(atual) = comando_de(g) else { continue };
        if !e_nosso_com(atual, marca) {
            continue;
        }
        if atual == novo || !sobrescreve {
            return "já estava";
        }
        g["hooks"][0]["command"] = json!(novo);
        return "atualizado";
    }
    grupos.push(json!({
        "matcher": matcher,
        "hooks": [{ "type": "command", "command": novo }]
    }));
    "ligado"
}

/// Escreve o comando no evento, substituindo o nosso se já existir.
/// Reinstalar não duplica -- e, quando o chamador não passa `--wrap`,
/// preserva a linha que já estava lá: quem encadeia outro roteador não
/// perde o encadeamento por rodar o instalador de novo.
#[cfg(test)]
fn garante(raiz: &mut Map<String, Value>, evento: &str, novo: &str, sobrescreve: bool) -> &'static str {
    garante_com(raiz, evento, novo, sobrescreve, MARCA, "Bash")
}

pub struct Plano {
    pub settings: PathBuf,
    pub binario: String,
    pub wrap: Option<String>,
    pub dry_run: bool,
}

/// Caminho absoluto, sempre: sessão spawnada (Remote Control, worker de
/// orquestração, subagente) pode subir com PATH mínimo e perder o hook
/// sem dizer nada.
pub fn binario_absoluto() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "codemode".into())
}

fn le(caminho: &Path) -> Result<Map<String, Value>, String> {
    match std::fs::read_to_string(caminho) {
        Err(_) => Ok(Map::new()),
        Ok(t) if t.trim().is_empty() => Ok(Map::new()),
        Ok(t) => serde_json::from_str::<Value>(&t)
            .map_err(|e| format!("{} não é JSON válido ({e}) -- recusando sobrescrever", caminho.display()))?
            .as_object()
            .cloned()
            .ok_or_else(|| format!("{} não é um objeto JSON", caminho.display())),
    }
}

fn grava(caminho: &Path, raiz: &Map<String, Value>) -> Result<(), String> {
    if let Some(pai) = caminho.parent() {
        let _ = std::fs::create_dir_all(pai);
    }
    if caminho.exists() {
        let bak = caminho.with_extension(format!("json.codemode-bak.{}", crate::hook::agora()));
        let _ = std::fs::copy(caminho, &bak);
    }
    let mut txt = serde_json::to_string_pretty(raiz).map_err(|e| e.to_string())?;
    txt.push('\n');
    std::fs::write(caminho, txt).map_err(|e| e.to_string())
}

#[cfg(test)]
pub fn instala(p: &Plano) -> Result<Vec<String>, String> {
    instala_host(p, "claude", "Bash")
}

pub fn instala_host(p: &Plano, host: &str, matcher: &str) -> Result<Vec<String>, String> {
    let mut raiz = le(&p.settings)?;
    let marca = format!("hook {host}");
    let pre = match &p.wrap {
        Some(w) => format!("'{}' hook {host} --wrap \"{w}\"", p.binario),
        None => format!("'{}' hook {host}", p.binario),
    };
    let post = format!("'{}' hook {host} --post", p.binario);
    let sobrescreve = p.wrap.is_some();
    let mut linhas = vec![
        format!("PreToolUse  {}", garante_com(&mut raiz, "PreToolUse", &pre, sobrescreve, &marca, matcher)),
        format!("PostToolUse {}", garante_com(&mut raiz, "PostToolUse", &post, true, &marca, matcher)),
    ];
    if p.dry_run {
        linhas.push("(--dry-run: nada escrito)".into());
        return Ok(linhas);
    }
    grava(&p.settings, &raiz)?;
    linhas.push(format!("settings: {}", p.settings.display()));
    Ok(linhas)
}

#[cfg(test)]
pub fn desinstala(caminho: &Path) -> Result<usize, String> {
    desinstala_host(caminho, MARCA)
}

pub fn desinstala_host(caminho: &Path, marca: &str) -> Result<usize, String> {
    let mut raiz = le(caminho)?;
    let mut removidos = 0;
    if let Some(hooks) = raiz.get_mut("hooks").and_then(|h| h.as_object_mut()) {
        for (_, grupos) in hooks.iter_mut() {
            let Some(lista) = grupos.as_array_mut() else { continue };
            let antes = lista.len();
            lista.retain(|g| !comando_de(g).is_some_and(|c| e_nosso_com(c, marca)));
            removidos += antes - lista.len();
        }
        // Evento que ficou vazio some: settings limpo é settings legível.
        hooks.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
    }
    if removidos > 0 {
        grava(caminho, &raiz)?;
    }
    Ok(removidos)
}

// ---------------------------------------------------------------------
// Antigravity CLI (`agy`). Formato e lugar diferentes do Claude: os hooks
// moram em `~/.gemini/config/hooks.json` (o `settings.json` do agy NÃO
// carrega hooks), e o arquivo mapeia NOME DE HOOK -> eventos. Ficamos com
// uma chave só, `codemode`, e é ela que a reinstalação troca e a
// desinstalação remove: hook de terceiro no mesmo arquivo nunca é tocado.
// ---------------------------------------------------------------------

const NOME_AGY: &str = "codemode";

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

pub fn caminho_agy() -> PathBuf {
    home().join(".gemini").join("config").join("hooks.json")
}

/// O comando do hook roda no shell do agy, que no Windows é PowerShell: um
/// caminho entre aspas simples (como o do Claude) viraria string, não
/// chamada. Barra normal e sem aspas funciona em PowerShell, cmd e sh; um
/// caminho com espaço exigiria aspas que variam por shell, então recusa em
/// vez de gravar um hook que falha em silêncio.
fn comando_agy(binario: &str) -> Result<String, String> {
    let b = binario.strip_prefix(r"\\?\").unwrap_or(binario).replace('\\', "/");
    if b.chars().any(char::is_whitespace) {
        return Err(format!(
            "o caminho do binário tem espaço ({b}); instale o codemode num caminho sem espaço para ligar o hook do agy"
        ));
    }
    Ok(format!("{b} hook agy"))
}

fn bloco_agy(comando: &str) -> Value {
    json!({
        "PreToolUse": [{
            "matcher": "run_command",
            "hooks": [{ "type": "command", "command": comando, "timeout": 10 }]
        }]
    })
}

pub fn instala_agy(caminho: &Path, binario: &str, dry_run: bool) -> Result<Vec<String>, String> {
    let mut raiz = le(caminho)?;
    let novo = bloco_agy(&comando_agy(binario)?);
    let estado = match raiz.get(NOME_AGY) {
        Some(atual) if *atual == novo => "já estava",
        Some(_) => "atualizado",
        None => "ligado",
    };
    let mut linhas = vec![format!("PreToolUse  {estado}")];
    if dry_run {
        linhas.push("(--dry-run: nada escrito)".into());
        return Ok(linhas);
    }
    if estado != "já estava" {
        raiz.insert(NOME_AGY.into(), novo);
        grava(caminho, &raiz)?;
    }
    linhas.push(format!("hooks: {}", caminho.display()));
    Ok(linhas)
}

pub fn desinstala_agy(caminho: &Path) -> Result<usize, String> {
    let mut raiz = le(caminho)?;
    let removidos = usize::from(raiz.remove(NOME_AGY).is_some());
    if removidos > 0 {
        grava(caminho, &raiz)?;
    }
    Ok(removidos)
}

// ---------------------------------------------------------------------
// OpenCode plugin (`~/.config/opencode/plugins/codemode.js`).
// ---------------------------------------------------------------------

fn opencode_plugin_js(binario: &str, wrap: Option<&str>) -> String {
    let b = binario.strip_prefix(r"\\?\").unwrap_or(binario).replace('\\', "/");
    let pre_args = match wrap.map(str::trim).filter(|w| !w.is_empty()) {
        Some(w) => format!(r#"["hook", "opencode", "--wrap", {w:?}]"#),
        None => r#"["hook", "opencode"]"#.to_string(),
    };
    format!(
        r#"// Auto-generated by codemode hooks install opencode (hook opencode)
import {{ execFileSync }} from "node:child_process";

const BIN = {b:?};
const PRE_ARGS = {pre_args};

export const CodemodePlugin = async () => ({{
  "tool.execute.before": async (input, output) => {{
    if (input?.tool !== "bash") return;
    try {{
      const res = execFileSync(BIN, PRE_ARGS, {{
        input: JSON.stringify({{ tool: input.tool, args: output.args }}),
        encoding: "utf8",
      }}).trim();
      if (res) {{
        const parsed = JSON.parse(res);
        if (parsed?.args) output.args = parsed.args;
      }}
    }} catch {{}}
  }},
  "tool.execute.after": async (input, output) => {{
    if (input?.tool !== "bash") return;
    try {{
      const res = execFileSync(BIN, ["hook", "opencode", "--post"], {{
        input: JSON.stringify({{
          tool: input.tool,
          args: output.args ?? input.args,
          sessionID: input.sessionID,
          directory: input.directory,
        }}),
        encoding: "utf8",
      }}).trim();
      if (res) {{
        const parsed = JSON.parse(res);
        if (parsed?.additionalContext && typeof output.output === "string") {{
          output.output += `\n\n${{parsed.additionalContext}}`;
        }}
      }}
    }} catch {{}}
  }},
}});
"#
    )
}

pub fn instala_opencode(
    caminho: &Path,
    binario: &str,
    wrap: Option<&str>,
    dry_run: bool,
) -> Result<Vec<String>, String> {
    let novo = opencode_plugin_js(binario, wrap);
    let estado = match std::fs::read_to_string(caminho) {
        Ok(atual) if atual == novo => "já estava",
        Ok(_) => "atualizado",
        Err(_) => "ligado",
    };
    let mut linhas = vec![format!("OpenCode    {estado}")];
    if dry_run {
        linhas.push("(--dry-run: nada escrito)".into());
        return Ok(linhas);
    }
    if estado != "já estava" {
        if let Some(pai) = caminho.parent() {
            let _ = std::fs::create_dir_all(pai);
        }
        std::fs::write(caminho, novo).map_err(|e| e.to_string())?;
    }
    linhas.push(format!("plugin: {}", caminho.display()));
    Ok(linhas)
}

pub fn desinstala_opencode(caminho: &Path) -> Result<usize, String> {
    let Ok(txt) = std::fs::read_to_string(caminho) else {
        return Ok(0);
    };
    if !txt.contains("hook opencode") {
        return Ok(0);
    }
    std::fs::remove_file(caminho).map_err(|e| e.to_string())?;
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_liga_sem_duplicar_e_preserva_hook_de_terceiro() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path().join("hooks.json");
        std::fs::write(&h, r#"{"safety-gate":{"PreToolUse":[{"matcher":"run_command","hooks":[{"type":"command","command":"./x.sh"}]}]}}"#).unwrap();
        let bin = r"\\?\C:\Users\x\.cargo\bin\codemode.exe";
        assert_eq!(instala_agy(&h, bin, false).unwrap()[0], "PreToolUse  ligado");
        assert_eq!(instala_agy(&h, bin, false).unwrap()[0], "PreToolUse  já estava");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&h).unwrap()).unwrap();
        assert_eq!(v["safety-gate"]["PreToolUse"][0]["hooks"][0]["command"], "./x.sh");
        let g = &v["codemode"]["PreToolUse"][0];
        assert_eq!(g["matcher"], "run_command");
        assert_eq!(g["hooks"][0]["command"], "C:/Users/x/.cargo/bin/codemode.exe hook agy");
        assert_eq!(instala_agy(&h, "/novo/codemode", false).unwrap()[0], "PreToolUse  atualizado");
    }

    #[test]
    fn agy_desinstala_so_a_chave_nossa() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path().join("hooks.json");
        std::fs::write(&h, r#"{"outro":{"Stop":[]}}"#).unwrap();
        instala_agy(&h, "/b/codemode", false).unwrap();
        assert_eq!(desinstala_agy(&h).unwrap(), 1);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&h).unwrap()).unwrap();
        assert!(v.get("codemode").is_none() && v.get("outro").is_some());
        assert_eq!(desinstala_agy(&h).unwrap(), 0);
    }

    #[test]
    fn agy_recusa_caminho_com_espaco_e_json_quebrado() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path().join("hooks.json");
        assert!(instala_agy(&h, "/Program Files/codemode", false).is_err());
        assert!(!h.exists());
        std::fs::write(&h, "{ quebrado").unwrap();
        assert!(instala_agy(&h, "/b/codemode", false).is_err());
        assert_eq!(std::fs::read_to_string(&h).unwrap(), "{ quebrado");
    }

    #[test]
    fn agy_dry_run_nao_escreve() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path().join("hooks.json");
        instala_agy(&h, "/b/codemode", true).unwrap();
        assert!(!h.exists());
    }

    #[test]
    fn codex_grok_e_opencode_instalam_e_desinstalam() {
        let d = tempfile::tempdir().unwrap();
        let cx = d.path().join("codex.json");
        assert_eq!(instala_host(&Plano { settings: cx.clone(), binario: "/b/codemode".into(), wrap: None, dry_run: false }, "codex", "Bash").unwrap()[0], "PreToolUse  ligado");
        assert_eq!(desinstala_host(&cx, "hook codex").unwrap(), 2);

        let gk = d.path().join("grok.json");
        instala_host(&Plano { settings: gk.clone(), binario: "/b/codemode".into(), wrap: None, dry_run: false }, "grok", "Bash|run_terminal_command").unwrap();
        let gv: Value = serde_json::from_str(&std::fs::read_to_string(&gk).unwrap()).unwrap();
        assert_eq!(gv["hooks"]["PreToolUse"][0]["matcher"], "Bash|run_terminal_command");
        assert_eq!(desinstala_host(&gk, "hook grok").unwrap(), 2);

        let oc = d.path().join("codemode.js");
        assert_eq!(instala_opencode(&oc, "/b/codemode", None, false).unwrap()[0], "OpenCode    ligado");
        assert_eq!(instala_opencode(&oc, "/b/codemode", None, false).unwrap()[0], "OpenCode    já estava");
        assert!(std::fs::read_to_string(&oc).unwrap().contains("tool.execute.before"));
        assert_eq!(desinstala_opencode(&oc).unwrap(), 1);
        assert!(!oc.exists());
    }

    fn plano(dir: &Path, wrap: Option<&str>) -> Plano {
        Plano {
            settings: dir.join("settings.json"),
            binario: "/opt/codemode".into(),
            wrap: wrap.map(str::to_string),
            dry_run: false,
        }
    }

    fn comandos(caminho: &Path, evento: &str) -> Vec<String> {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(caminho).unwrap()).unwrap();
        v["hooks"][evento]
            .as_array()
            .map(|a| a.iter().filter_map(|g| comando_de(g).map(str::to_string)).collect())
            .unwrap_or_default()
    }

    #[test]
    fn liga_nos_dois_eventos_e_nao_duplica() {
        let d = tempfile::tempdir().unwrap();
        let p = plano(d.path(), None);
        instala(&p).unwrap();
        instala(&p).unwrap();
        instala(&p).unwrap();
        assert_eq!(comandos(&p.settings, "PreToolUse"), vec!["'/opt/codemode' hook claude"]);
        assert_eq!(comandos(&p.settings, "PostToolUse"), vec!["'/opt/codemode' hook claude --post"]);
    }

    #[test]
    fn preserva_hook_de_terceiro_e_o_wrap_ja_configurado() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("settings.json");
        std::fs::write(&s, r#"{"env":{"X":"1"},"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"outro-hook"}]}]}}"#).unwrap();
        // Primeira instalação COM wrap (é o que o operador escolheu).
        instala(&plano(d.path(), Some("'/bin/cv' shrink --"))).unwrap();
        // Reinstalação sem passar wrap não pode apagar a escolha anterior.
        instala(&plano(d.path(), None)).unwrap();
        let pre = comandos(&s, "PreToolUse");
        assert!(pre.contains(&"outro-hook".to_string()), "{pre:?}");
        assert!(pre.iter().any(|c| c.contains("--wrap")), "wrap perdido: {pre:?}");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&s).unwrap()).unwrap();
        assert_eq!(v["env"]["X"], "1", "resto do settings foi mexido");
    }

    #[test]
    fn desinstala_tira_so_o_nosso() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("settings.json");
        std::fs::write(&s, r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"outro-hook"}]}]}}"#).unwrap();
        instala(&plano(d.path(), None)).unwrap();
        assert_eq!(desinstala(&s).unwrap(), 2);
        assert_eq!(comandos(&s, "PreToolUse"), vec!["outro-hook"]);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&s).unwrap()).unwrap();
        assert!(v["hooks"].get("PostToolUse").is_none(), "evento vazio deveria sumir");
        assert_eq!(desinstala(&s).unwrap(), 0, "desinstalar de novo não é erro");
    }

    #[test]
    fn json_quebrado_e_recusa_e_nao_estrago() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("settings.json");
        std::fs::write(&s, "{ não é json").unwrap();
        assert!(instala(&plano(d.path(), None)).is_err());
        assert_eq!(std::fs::read_to_string(&s).unwrap(), "{ não é json");
    }

    #[test]
    fn dry_run_nao_escreve() {
        let d = tempfile::tempdir().unwrap();
        let mut p = plano(d.path(), None);
        p.dry_run = true;
        instala(&p).unwrap();
        assert!(!p.settings.exists());
    }
}
