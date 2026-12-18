//! Opt-in Elasticsearch OSS for legacy test suites. One restricted loopback
//! node per session, with no global JVM, index or configuration changes.
use crate::*;

pub fn enabled(spec: &Spec) -> bool {
    spec.services
        .get("elasticsearch")
        .is_some_and(|svc| svc.kind == "elasticsearch")
}

pub fn java_home() -> Result<&'static str> {
    [
        "/opt/homebrew/opt/openjdk@21/libexec/openjdk.jdk/Contents/Home",
        "/Library/Java/JavaVirtualMachines/openjdk-21.jdk/Contents/Home",
        "/Library/Java/JavaVirtualMachines/temurin-21.jdk/Contents/Home",
    ]
    .into_iter()
    .find(|p| Path::new(p).join("bin/java").is_file())
    .context("RUNTIME_UNAVAILABLE: Elasticsearch 6.8.2 needs an existing local JDK 21")
}

pub fn configure(env: &mut Vars, port: u16) {
    env.insert("ELASTICSEARCH_HOST".into(), "127.0.0.1".into());
    env.insert("ELASTICSEARCH_PORT".into(), port.to_string());
    env.insert("ELASTICSEARCH_SCHEME".into(), "http".into());
    env.insert(
        "ELASTICSEARCH_URL".into(),
        format!("http://127.0.0.1:{port}"),
    );
}

pub fn start(home: &Path, s: &Session, dir: &Path) -> Result<()> {
    let base = runtime::path(home, &s.versions, "elasticsearch")?;
    let port = s.ports["elasticsearch"];
    let config = dir.join("es-config");
    fs::create_dir(&config)?;
    fs::copy(
        base.join("config/log4j2.properties"),
        config.join("log4j2.properties"),
    )?;
    File::create(config.join("elasticsearch.yml"))?;
    // Keep distribution system properties. Old GC flags, heap dumps and
    // logs relative to the read-only installation are inappropriate here.
    let options = fs::read_to_string(base.join("config/jvm.options"))?;
    let mut flags: Vec<_> = options
        .lines()
        .filter(|l| l.starts_with("-D") || l.starts_with("9-:-D"))
        .collect();
    flags.extend([
        "-Xms32m",
        "-Xmx192m",
        "-XX:ActiveProcessorCount=2",
        "-XX:+UseSerialGC",
        "-XX:TieredStopAtLevel=1",
        "-XX:ReservedCodeCacheSize=32m",
        "-Dlog4j2.formatMsgNoLookups=true",
        "-Djava.security.manager=allow",
    ]);
    fs::write(config.join("jvm.options"), flags.join("\n"))?;
    let env = Vars::from([
        ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ("HOME".into(), strpath(&dir.join("home"))),
        ("JAVA_HOME".into(), java_home()?.into()),
        ("ES_TMPDIR".into(), strpath(&dir.join("tmp"))),
        ("ES_PATH_CONF".into(), strpath(&config)),
    ]);
    let args = vec![
        strpath(&base.join("bin/elasticsearch")),
        "-Ediscovery.type=single-node".into(),
        "-Enetwork.host=127.0.0.1".into(),
        format!("-Ehttp.port={port}"),
        "-Etransport.tcp.port=0".into(),
        format!("-Epath.data={}", dir.join("es-data").display()),
        format!("-Epath.logs={}", dir.join("es-logs").display()),
        format!("-Ecluster.name={}", s.id),
    ];
    let id = Unit::new(dir, &env, isolation::wrap(s, dir, args)?).launch(dir, "elasticsearch")?;
    ready(id, || probe(port, Some("/")))
}
