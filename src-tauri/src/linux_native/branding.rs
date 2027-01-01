use adw::prelude::*;

// Card text can wrap into several lines when tiled. Keep the badge's
// allocation independent of the row height, including transport fallbacks.
fn centered_logo(image: gtk::Image) -> gtk::Image {
    image.set_halign(gtk::Align::Center);
    image.set_valign(gtk::Align::Center);
    image
}

thread_local! {
    /// Decoded logos, keyed by the address of their embedded bytes. Every row
    /// for one client or server shares a texture instead of decoding it again.
    static TEXTURES: std::cell::RefCell<std::collections::HashMap<usize, gtk::gdk::Texture>> =
        std::cell::RefCell::default();
}

fn texture(bytes: &'static [u8]) -> Option<gtk::gdk::Texture> {
    let key = bytes.as_ptr() as usize;
    if let Some(texture) = TEXTURES.with(|cache| cache.borrow().get(&key).cloned()) {
        return Some(texture);
    }
    let texture = gtk::gdk::Texture::from_bytes(&gtk::glib::Bytes::from_static(bytes)).ok()?;
    TEXTURES.with(|cache| cache.borrow_mut().insert(key, texture.clone()));
    Some(texture)
}

fn png_image(bytes: &'static [u8], css_class: &str) -> gtk::Image {
    let image = texture(bytes)
        .map(|texture| gtk::Image::from_paintable(Some(&texture)))
        .unwrap_or_default();
    image.add_css_class(css_class);
    centered_logo(image)
}

pub(super) fn toolport_mark() -> gtk::Image {
    png_image(
        include_bytes!("../../icons/32x32.png"),
        "toolport-brand-mark",
    )
}

/// Client marks whose art is black, so dark themes must lighten them.
const MONO_CLIENT_LOGOS: &[&str] = &[
    "amazon-q",
    "amp",
    "anythingllm",
    "boltai",
    "cline",
    "command-code",
    "continue",
    "cursor",
    "devin-cli",
    "droid",
    "github-copilot-cli",
    "goose",
    "grok",
    "hermes",
    "kilo-code",
    "kimi-code",
    "lm-studio",
    "opencode",
    "openhands",
    "pi",
    "roo-code",
    "windsurf",
];

pub(super) fn client_logo(id: &str) -> gtk::Image {
    let id = id.split('@').next().unwrap_or(id);
    let bytes: Option<&'static [u8]> = match id {
        "claude-desktop" => Some(include_bytes!("../../icons/client-logos/claude.png")),
        "claude-code" => Some(include_bytes!("../../icons/client-logos/claude-code.png")),
        "cursor" => Some(include_bytes!("../../icons/client-logos/cursor.png")),
        "vscode" | "vscode-insiders" => Some(include_bytes!("../../icons/client-logos/vscode.png")),
        "codex" => Some(include_bytes!("../../icons/client-logos/codex.png")),
        "antigravity" => Some(include_bytes!("../../icons/client-logos/antigravity.png")),
        "gemini-cli" => Some(include_bytes!("../../icons/client-logos/gemini-cli.png")),
        "cline" => Some(include_bytes!("../../icons/client-logos/cline.png")),
        "roo-code" => Some(include_bytes!("../../icons/client-logos/roo-code.png")),
        "kiro" => Some(include_bytes!("../../icons/client-logos/kiro.png")),
        "lm-studio" => Some(include_bytes!("../../icons/client-logos/lm-studio.png")),
        "goose" => Some(include_bytes!("../../icons/client-logos/goose.png")),
        "hermes" => Some(include_bytes!("../../icons/client-logos/hermes.png")),
        "windsurf" | "devin-cli" => Some(include_bytes!("../../icons/client-logos/devin.png")),
        "warp" => Some(include_bytes!("../../icons/client-logos/warp.png")),
        "zed" => Some(include_bytes!("../../icons/client-logos/zed.png")),
        "amazon-q" => Some(include_bytes!("../../icons/client-logos/amazon-q.png")),
        "grok" => Some(include_bytes!("../../icons/client-logos/grok.png")),
        "opencode" => Some(include_bytes!("../../icons/client-logos/opencode.png")),
        "qwen-code" => Some(include_bytes!("../../icons/client-logos/qwen-code.png")),
        "kimi-code" => Some(include_bytes!("../../icons/client-logos/kimi-code.png")),
        "deepseek-harness" => Some(include_bytes!(
            "../../icons/client-logos/deepseek-harness.png"
        )),
        "reasonix" => Some(include_bytes!("../../icons/client-logos/reasonix.png")),
        "codewhale" => Some(include_bytes!("../../icons/client-logos/codewhale.png")),
        "openclaw" => Some(include_bytes!("../../icons/client-logos/openclaw.png")),
        "openhands" => Some(include_bytes!("../../icons/client-logos/openhands.png")),
        "nanobot" => Some(include_bytes!("../../icons/client-logos/nanobot.png")),
        "junie" => Some(include_bytes!("../../icons/client-logos/junie.png")),
        "kilo-code" => Some(include_bytes!("../../icons/client-logos/kilo-code.png")),
        "github-copilot-cli" => Some(include_bytes!(
            "../../icons/client-logos/github-copilot-cli.png"
        )),
        "amp" => Some(include_bytes!("../../icons/client-logos/amp.png")),
        "pi" => Some(include_bytes!("../../icons/client-logos/pi.png")),
        "omp" => Some(include_bytes!("../../icons/client-logos/omp.png")),
        "droid" => Some(include_bytes!("../../icons/client-logos/droid.png")),
        "boltai" => Some(include_bytes!("../../icons/client-logos/boltai.png")),
        "anythingllm" => Some(include_bytes!("../../icons/client-logos/anythingllm.png")),
        "continue" => Some(include_bytes!("../../icons/client-logos/continue.png")),
        "command-code" => Some(include_bytes!("../../icons/client-logos/command-code.png")),
        "crush" => Some(include_bytes!("../../icons/client-logos/crush.png")),
        "jan" => Some(include_bytes!("../../icons/client-logos/jan.png")),
        "witsy" => Some(include_bytes!("../../icons/client-logos/witsy.png")),
        "zcode" => Some(include_bytes!("../../icons/client-logos/zcode.png")),
        "codebuddy-code" => Some(include_bytes!(
            "../../icons/client-logos/codebuddy-code.png"
        )),
        "workbuddy" | "workbuddy-ai" => {
            Some(include_bytes!("../../icons/client-logos/workbuddy.png"))
        }
        _ => None,
    };
    bytes.map_or_else(
        || {
            let image = gtk::Image::from_icon_name("computer-symbolic");
            image.add_css_class("toolport-card-icon");
            centered_logo(image)
        },
        |bytes| {
            // The art is 64 px so it stays sharp on scaled displays.
            let image = png_image(bytes, "toolport-client-logo");
            image.set_pixel_size(32);
            if MONO_CLIENT_LOGOS.contains(&id) {
                image.add_css_class("toolport-mono-logo");
            }
            image
        },
    )
}

/// True when `needle` appears in `name` as a whole word rather than as a
/// substring of a longer one.
fn name_has_word(name: &str, needle: &str) -> bool {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word == needle)
}

fn server_logo_key(name: &str) -> Option<&'static str> {
    let name = name.to_lowercase();
    [
        ("agent-inception", "agent-inception"),
        ("agent-qa", "agent-qa"),
        ("stripe", "stripe"),
        ("github", "github"),
        ("vercel", "vercel"),
        ("sentry", "sentry"),
        ("cloudflare", "cloudflare"),
        ("clerk", "clerk"),
        ("amazon web services", "amazonwebservices"),
        ("aws", "amazonwebservices"),
        ("kubernetes", "kubernetes"),
        ("chrome devtools", "googlechrome"),
        ("supabase", "supabase"),
        ("neon", "neon"),
        ("postgres", "postgresql"),
        ("mongo", "mongodb"),
        ("elastic", "elasticsearch"),
        ("qdrant", "qdrant"),
        ("notion", "notion"),
        ("linear", "linear"),
        ("trello", "trello"),
        ("revenuecat", "revenuecat"),
        ("revenue cat", "revenuecat"),
        ("redis", "redis"),
        ("postman", "postman"),
        ("atlassian", "atlassian"),
        ("jira", "jira"),
        ("asana", "asana"),
        ("airtable", "airtable"),
        ("todoist", "todoist"),
        ("slack", "slack"),
        ("twilio", "twilio"),
        ("postiz", "postiz"),
        ("hugging face", "huggingface"),
        ("openrouter", "openrouter"),
        ("brave", "brave"),
        ("perplexity", "perplexity"),
        ("figma", "figma"),
        ("resend", "resend"),
        ("n8n", "n8n"),
        ("apify", "apify"),
        ("browserbase", "browserbase"),
        ("composio", "composio"),
        ("context7", "context7"),
        ("dataforseo", "dataforseo"),
        ("deepwiki", "deepwiki"),
        ("firecrawl", "firecrawl"),
        ("keenable", "keenable"),
        ("langfuse", "langfuse"),
        ("linode", "linode"),
        ("microsoft", "microsoft"),
        ("parallel search", "parallel"),
        ("playwright", "playwright"),
        ("tavily", "tavily"),
    ]
    .into_iter()
    .find_map(|(needle, key)| name.contains(needle).then_some(key))
    // `git` is matched last and on a word boundary, because plain `contains`
    // finds it inside unrelated names: "digitalocean" carries "git" at offset 2
    // and would otherwise wear the Git logo. `github` is matched above, by name.
    .or_else(|| name_has_word(&name, "git").then_some("git"))
    .or_else(|| name_has_word(&name, "exa").then_some("exa"))
    // Other servers are called "Mint Agent" and "Mint for Mac": match the whole
    // name, or a copy such as "Mint (2)".
    .or_else(|| (name == "mint" || name.starts_with("mint (")).then_some("mint"))
    // These names are ordinary words. Match them only as the leading word, so a
    // "Team memory" or "Home Depot" server keeps its transport badge.
    .or_else(|| {
        [
            ("depot", "depot"),
            ("fetch", "fetch"),
            ("filesystem", "filesystem"),
            ("memory", "memory"),
            ("sequential thinking", "sequentialthinking"),
            ("time", "time"),
        ]
        .into_iter()
        .find_map(|(lead, key)| {
            name.strip_prefix(lead)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
                .then_some(key)
        })
    })
}

pub(super) fn server_logo(name: &str, transport: &str) -> gtk::Image {
    let bytes: Option<&'static [u8]> = match server_logo_key(name) {
        Some("agent-inception") => Some(include_bytes!(
            "../../icons/server-logos/agent-inception.png"
        )),
        Some("agent-qa") => Some(include_bytes!("../../icons/server-logos/agent-qa.png")),
        Some("stripe") => Some(include_bytes!("../../icons/server-logos/stripe.png")),
        Some("github") => Some(include_bytes!("../../icons/server-logos/github.png")),
        Some("vercel") => Some(include_bytes!("../../icons/server-logos/vercel.png")),
        Some("sentry") => Some(include_bytes!("../../icons/server-logos/sentry.png")),
        Some("cloudflare") => Some(include_bytes!("../../icons/server-logos/cloudflare.png")),
        Some("clerk") => Some(include_bytes!("../../icons/server-logos/clerk.png")),
        Some("amazonwebservices") => Some(include_bytes!(
            "../../icons/server-logos/amazonwebservices.png"
        )),
        Some("kubernetes") => Some(include_bytes!("../../icons/server-logos/kubernetes.png")),
        Some("googlechrome") => Some(include_bytes!("../../icons/server-logos/googlechrome.png")),
        Some("supabase") => Some(include_bytes!("../../icons/server-logos/supabase.png")),
        Some("neon") => Some(include_bytes!("../../icons/server-logos/neon.png")),
        Some("postgresql") => Some(include_bytes!("../../icons/server-logos/postgresql.png")),
        Some("mongodb") => Some(include_bytes!("../../icons/server-logos/mongodb.png")),
        Some("elasticsearch") => Some(include_bytes!("../../icons/server-logos/elasticsearch.png")),
        Some("qdrant") => Some(include_bytes!("../../icons/server-logos/qdrant.png")),
        Some("notion") => Some(include_bytes!("../../icons/server-logos/notion.png")),
        Some("linear") => Some(include_bytes!("../../icons/server-logos/linear.png")),
        Some("trello") => Some(include_bytes!("../../icons/server-logos/trello.png")),
        Some("revenuecat") => Some(include_bytes!("../../icons/server-logos/revenuecat.png")),
        Some("redis") => Some(include_bytes!("../../icons/server-logos/redis.png")),
        Some("postman") => Some(include_bytes!("../../icons/server-logos/postman.png")),
        Some("atlassian") => Some(include_bytes!("../../icons/server-logos/atlassian.png")),
        Some("jira") => Some(include_bytes!("../../icons/server-logos/jira.png")),
        Some("asana") => Some(include_bytes!("../../icons/server-logos/asana.png")),
        Some("airtable") => Some(include_bytes!("../../icons/server-logos/airtable.png")),
        Some("todoist") => Some(include_bytes!("../../icons/server-logos/todoist.png")),
        Some("slack") => Some(include_bytes!("../../icons/server-logos/slack.png")),
        Some("twilio") => Some(include_bytes!("../../icons/server-logos/twilio.png")),
        Some("postiz") => Some(include_bytes!("../../icons/server-logos/postiz.png")),
        Some("huggingface") => Some(include_bytes!("../../icons/server-logos/huggingface.png")),
        Some("openrouter") => Some(include_bytes!("../../icons/server-logos/openrouter.png")),
        Some("brave") => Some(include_bytes!("../../icons/server-logos/brave.png")),
        Some("perplexity") => Some(include_bytes!("../../icons/server-logos/perplexity.png")),
        Some("figma") => Some(include_bytes!("../../icons/server-logos/figma.png")),
        Some("resend") => Some(include_bytes!("../../icons/server-logos/resend.png")),
        Some("n8n") => Some(include_bytes!("../../icons/server-logos/n8n.png")),
        Some("git") => Some(include_bytes!("../../icons/server-logos/git.png")),
        Some("apify") => Some(include_bytes!("../../icons/server-logos/apify.png")),
        Some("browserbase") => Some(include_bytes!("../../icons/server-logos/browserbase.png")),
        Some("composio") => Some(include_bytes!("../../icons/server-logos/composio.png")),
        Some("context7") => Some(include_bytes!("../../icons/server-logos/context7.png")),
        Some("dataforseo") => Some(include_bytes!("../../icons/server-logos/dataforseo.png")),
        Some("deepwiki") => Some(include_bytes!("../../icons/server-logos/deepwiki.png")),
        Some("depot") => Some(include_bytes!("../../icons/server-logos/depot.png")),
        Some("exa") => Some(include_bytes!("../../icons/server-logos/exa.png")),
        Some("fetch") => Some(include_bytes!("../../icons/server-logos/fetch.png")),
        Some("filesystem") => Some(include_bytes!("../../icons/server-logos/filesystem.png")),
        Some("firecrawl") => Some(include_bytes!("../../icons/server-logos/firecrawl.png")),
        Some("keenable") => Some(include_bytes!("../../icons/server-logos/keenable.png")),
        Some("mint") => Some(include_bytes!("../../icons/server-logos/mint.png")),
        Some("langfuse") => Some(include_bytes!("../../icons/server-logos/langfuse.png")),
        Some("linode") => Some(include_bytes!("../../icons/server-logos/linode.png")),
        Some("memory") => Some(include_bytes!("../../icons/server-logos/memory.png")),
        Some("microsoft") => Some(include_bytes!("../../icons/server-logos/microsoft.png")),
        Some("parallel") => Some(include_bytes!("../../icons/server-logos/parallel.png")),
        Some("playwright") => Some(include_bytes!("../../icons/server-logos/playwright.png")),
        Some("sequentialthinking") => Some(include_bytes!(
            "../../icons/server-logos/sequentialthinking.png"
        )),
        Some("tavily") => Some(include_bytes!("../../icons/server-logos/tavily.png")),
        Some("time") => Some(include_bytes!("../../icons/server-logos/time.png")),
        _ => None,
    };
    bytes.map_or_else(
        || {
            let icon =
                gtk::Image::from_icon_name(if transport == "Local stdio" || transport == "stdio" {
                    "utilities-terminal-symbolic"
                } else {
                    "network-server-symbolic"
                });
            icon.add_css_class("toolport-card-icon");
            centered_logo(icon)
        },
        |bytes| png_image(bytes, "toolport-server-logo"),
    )
}

#[cfg(test)]
mod tests {

    /// Exercises GTK allocation, not just alignment properties. A taller card
    /// must not turn provider marks or neutral fallback badges into rectangles.
    #[test]
    #[ignore = "requires a GTK display; run inside isolated omabox"]
    fn logo_badges_stay_square_in_tall_cards() {
        use adw::prelude::*;
        gtk::init().unwrap();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let images = [
            super::server_logo("Trello", "http"),
            super::server_logo("RevenueCat", "http"),
            super::server_logo("private MCP", "http"),
            super::server_logo("private tool", "stdio"),
            super::client_logo("cursor"),
            super::client_logo("unknown client"),
        ];
        for image in &images {
            row.append(image);
        }
        let window = gtk::Window::builder().child(&row).build();
        for height in [120, 220] {
            row.set_size_request(-1, height);
            window.present();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let context = gtk::glib::MainContext::default();
            while row.height() < height && std::time::Instant::now() < deadline {
                while context.pending() {
                    context.iteration(false);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(
                row.height() >= height,
                "card must receive its tall allocation"
            );
            for image in &images {
                assert!(image.width() > 0 && image.width() <= 32);
                assert_eq!(image.width(), image.height(), "badge must stay square");
            }
        }
        window.close();
    }

    /// Ordered substring matching found "git" inside unrelated names:
    /// "digitalocean" carries it at offset 2 and wore the Git logo.
    #[test]
    fn a_name_that_merely_contains_git_does_not_get_the_git_logo() {
        assert_eq!(server_logo_key("DigitalOcean"), None);
        assert_eq!(server_logo_key("Digital Ocean MCP"), None);
        assert_eq!(server_logo_key("git"), Some("git"));
        assert_eq!(server_logo_key("Git MCP"), Some("git"));
        assert_eq!(server_logo_key("GitHub"), Some("github"));
    }

    #[test]
    fn every_curated_catalog_server_has_a_logo() {
        let missing: Vec<String> = crate::catalog::curated()
            .into_iter()
            .map(|entry| entry.name)
            .filter(|name| server_logo_key(name).is_none())
            .collect();
        assert!(
            missing.is_empty(),
            "catalog servers without a logo: {missing:?}"
        );
    }

    #[test]
    fn reference_server_icons_match_only_the_leading_word() {
        assert_eq!(server_logo_key("Time"), Some("time"));
        assert_eq!(server_logo_key("Memory"), Some("memory"));
        assert_eq!(
            server_logo_key("Sequential Thinking"),
            Some("sequentialthinking")
        );
        assert_eq!(server_logo_key("Showtime"), None);
        assert_eq!(server_logo_key("Team memory"), None);
        assert_eq!(server_logo_key("Depot"), Some("depot"));
        assert_eq!(server_logo_key("Home Depot"), None);
        assert_eq!(server_logo_key("Mint"), Some("mint"));
        assert_eq!(server_logo_key("Mint (2)"), Some("mint"));
        assert_eq!(server_logo_key("Mintlify"), None);
        assert_eq!(server_logo_key("Mint Agent"), None);
        assert_eq!(server_logo_key("Peppermint"), None);
        assert_eq!(server_logo_key("Exa Search"), Some("exa"));
        assert_eq!(server_logo_key("Hexagon"), None);
    }
    use super::server_logo_key;

    #[test]
    fn curated_variants_map_to_provider_marks() {
        assert_eq!(server_logo_key("agent-inception"), Some("agent-inception"));
        assert_eq!(server_logo_key("Stripe (Full API)"), Some("stripe"));
        assert_eq!(server_logo_key("Cloudflare Docs"), Some("cloudflare"));
        assert_eq!(server_logo_key("Jira Production"), Some("jira"));
        assert_eq!(server_logo_key("Trello (work)"), Some("trello"));
        assert_eq!(server_logo_key("RevenueCat"), Some("revenuecat"));
        assert_eq!(
            server_logo_key("Revenue Cat (personal)"),
            Some("revenuecat")
        );
        assert_eq!(server_logo_key("Redis"), Some("redis"));
        assert_eq!(server_logo_key("Postman"), Some("postman"));
        assert_eq!(server_logo_key("private MCP"), None);
    }
}
