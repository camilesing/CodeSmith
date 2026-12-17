//! Approval request copy in the thread's language.
//!
//! `approval.required` is the one piece of host-composed prose a desktop or
//! mobile client shows the user verbatim, and it used to be the tool's own
//! English description (or a hard-coded English sentence for a path grant).
//! The base prompt tells the model to mirror the user's language
//! (`crates/prompts/src/assets/base.md`); this module applies the same rule to
//! the runtime's request: [`detect_language`] classifies the thread's first
//! user message once, the record keeps the tag (`ThreadRecord::language`), and
//! [`tool_request`] / [`path_request`] render the two prompts the runtime
//! raises in that language.
//!
//! Known limitations: scripts without copy here (Arabic, Hebrew, Thai, Greek,
//! Devanagari) fall back to English; the Latin-script languages are told apart
//! by a small stop-word table, so a short or code-heavy prompt reads as
//! English; the model's `intent_summary` passes through untouched (the base
//! prompt already mirrors it); the REPL prompt keeps its own English legend.

/// The languages with copy below whose script is Latin, with the stop words
/// that tell them apart. Order is the tie-break: English first, so a prompt
/// with no hit at all reads as English.
const LATIN_LANGUAGES: [(&str, &[&str]); 5] = [
    (
        "en",
        &[
            " the ", " and ", " that ", " with ", " this ", " not ", " for ", " is ", " of ",
        ],
    ),
    (
        "es",
        &[
            " el ", " los ", " las ", " que ", " para ", " con ", " una ", " por ", " como ",
        ],
    ),
    (
        "fr",
        &[
            " les ", " une ", " est ", " et ", " pour ", " dans ", " avec ", " sur ", " vous ",
        ],
    ),
    (
        "de",
        &[
            " der ", " die ", " das ", " und ", " ist ", " nicht ", " ein ", " eine ", " mit ",
        ],
    ),
    (
        "pt",
        &[
            " não ", " uma ", " para ", " com ", " você ", " isso ", " dos ", " das ", " mais ",
        ],
    ),
];

/// The language `text` is written in: a primary tag among the languages
/// [`tool_request`] has copy for.
///
/// Scripts decide first — kana is Japanese, hangul Korean, han Chinese,
/// Cyrillic Russian — because a few characters of a script are a surer signal
/// than word frequency, and they survive a prompt padded with English paths
/// and identifiers. Latin-script text is scored against [`LATIN_LANGUAGES`].
#[must_use]
pub fn detect_language(text: &str) -> &'static str {
    let (mut kana, mut hangul, mut han, mut cyrillic) = (false, false, false, false);
    for ch in text.chars() {
        match ch {
            '\u{3040}'..='\u{30FF}' => kana = true,
            '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' | '\u{AC00}'..='\u{D7AF}' => {
                hangul = true
            }
            '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2FA1F}' => han = true,
            '\u{0400}'..='\u{04FF}' => cyrillic = true,
            _ => {}
        }
    }
    if kana {
        return "ja";
    }
    if hangul {
        return "ko";
    }
    if han {
        return "zh";
    }
    if cyrillic {
        return "ru";
    }
    let padded = format!(" {} ", text.to_lowercase());
    let mut best = ("en", 0_usize);
    for &(lang, words) in &LATIN_LANGUAGES {
        let score: usize = words.iter().map(|word| padded.matches(word).count()).sum();
        if score > best.1 {
            best = (lang, score);
        }
    }
    best.0
}

/// The request for a gated tool call: names the tool and asks for the decision.
#[must_use]
pub fn tool_request(language: &str, tool_name: &str) -> String {
    match primary_subtag(language).as_str() {
        "zh" => format!("工具 {tool_name} 请求执行一次需要审批的操作"),
        "ja" => format!("ツール {tool_name} が承認を必要とする操作を実行しようとしています"),
        "ko" => format!("도구 {tool_name}이(가) 승인이 필요한 작업을 요청합니다"),
        "es" => format!("La herramienta {tool_name} solicita permiso para ejecutar una operación"),
        "fr" => format!("L'outil {tool_name} demande l'autorisation d'exécuter une opération"),
        "de" => format!("Tool {tool_name} bittet um Genehmigung für eine Operation"),
        "ru" => format!("Инструмент {tool_name} запрашивает разрешение на выполнение операции"),
        "pt" => format!("A ferramenta {tool_name} solicita permissão para executar uma operação"),
        _ => format!("Tool {tool_name} requests approval to run an operation"),
    }
}

/// The request for a tool call that targets `path`, outside the workspace.
#[must_use]
pub fn path_request(language: &str, tool_name: &str, path: &str) -> String {
    match primary_subtag(language).as_str() {
        "zh" => format!("允许 {tool_name} 访问工作区之外的路径：{path}"),
        "ja" => format!(
            "ツール {tool_name} がワークスペース外のパスへのアクセスを要求しています：{path}"
        ),
        "ko" => {
            format!("도구 {tool_name}이(가) 작업 공간 밖의 경로에 대한 접근을 요청합니다: {path}")
        }
        "es" => format!(
            "Permitir que {tool_name} acceda a una ruta fuera del espacio de trabajo: {path}"
        ),
        "fr" => format!(
            "Autoriser {tool_name} à accéder à un chemin hors de l'espace de travail : {path}"
        ),
        "de" => format!(
            "{tool_name} soll auf einen Pfad außerhalb des Arbeitsbereichs zugreifen: {path}"
        ),
        "ru" => {
            format!("Инструмент {tool_name} запрашивает доступ к пути вне рабочей области: {path}")
        }
        "pt" => {
            format!("Permitir que {tool_name} acesse um caminho fora do espaço de trabalho: {path}")
        }
        _ => format!("Allow {tool_name} to access a path outside the workspace: {path}"),
    }
}

/// The primary subtag of a language tag (`zh-CN` → `zh`), lowercase.
fn primary_subtag(language: &str) -> String {
    language
        .trim()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_decides_before_words() {
        assert_eq!(
            detect_language("帮我修一下 login 的 bug，顺便跑一下 cargo test"),
            "zh"
        );
        assert_eq!(detect_language("ファイルを修正してください"), "ja");
        assert_eq!(detect_language("修正して"), "ja", "kana outranks the kanji");
        assert_eq!(
            detect_language("修改文件"),
            "zh",
            "kanji without kana is Chinese"
        );
        assert_eq!(detect_language("파일을 수정해 주세요"), "ko");
        assert_eq!(detect_language("Исправь ошибку в файле"), "ru");
    }

    #[test]
    fn latin_scripts_score_against_the_stop_words() {
        assert_eq!(
            detect_language("Please fix the login bug and add a test for it"),
            "en"
        );
        assert_eq!(
            detect_language("Bitte behebe den Fehler in der Datei und füge einen Test hinzu"),
            "de"
        );
        assert_eq!(
            detect_language("Corrige l'erreur dans le fichier et ajoute un test"),
            "fr"
        );
        assert_eq!(
            detect_language("Por favor corrige el error del archivo para que pase el test"),
            "es"
        );
        assert_eq!(
            detect_language("Não sei o que isso faz, mas você pode corrigir com um teste"),
            "pt"
        );
        assert_eq!(detect_language(""), "en");
        assert_eq!(
            detect_language("cargo test -p cli"),
            "en",
            "code reads as English"
        );
    }

    #[test]
    fn a_chinese_prompt_stays_chinese_under_english_noise() {
        // The attachment appendix is English boilerplate around the user's text.
        let content = "看看这个文件 [attachment] path/to/the/module.rs — the file is \
attached with the full content of the module and the rest of the workspace";
        assert_eq!(detect_language(content), "zh");
    }

    #[test]
    fn copy_follows_the_language_and_falls_back_to_english() {
        assert_eq!(
            tool_request("zh-CN", "exec_shell"),
            "工具 exec_shell 请求执行一次需要审批的操作"
        );
        assert_eq!(
            path_request("en", "read_file", "/etc/hosts"),
            "Allow read_file to access a path outside the workspace: /etc/hosts"
        );
        assert_eq!(
            tool_request("xx", "web_search"),
            "Tool web_search requests approval to run an operation"
        );
        for lang in ["zh", "en", "ja", "ko", "es", "fr", "de", "ru", "pt"] {
            assert!(tool_request(lang, "t").contains('t'), "{lang}");
            assert!(path_request(lang, "t", "/p").contains("/p"), "{lang}");
        }
    }
}
