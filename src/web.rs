use crate::*;
fn safe(p: &Path) -> Result<String> {
    let s = strpath(p);
    ensure!(
        !s.contains(['"', '\n', '\r', '$', '\\', ';', '{', '}']),
        "INVALID_PATH: Unsafe web root"
    );
    Ok(s)
}
// nginx opens includes after SIGHUP. Publish a single snapshot so simultaneous
// shutdowns cannot remove a site between the glob expansion and open().
fn publish_sites(g: &Path, include: impl Fn(&str) -> bool) -> Result<bool> {
    use std::io::Write;
    let mut snapshot = tempfile::NamedTempFile::new_in(g)?;
    let mut any = false;
    for entry in fs::read_dir(g)? {
        let path = entry?.path();
        if path.extension().is_some_and(|s| s == "site")
            && path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(&include)
        {
            snapshot.write_all(&fs::read(path)?)?;
            writeln!(snapshot)?;
            any = true;
        }
    }
    snapshot.persist(g.join("sites.conf"))?;
    Ok(any)
}

pub fn gateway(
    h: &Path,
    nginx: &Path,
    sockets: &BTreeMap<String, std::net::TcpListener>,
) -> Result<Unit> {
    let g = h.join("gateway");
    fs::create_dir_all(g.join("logs"))?;
    publish_sites(&g, |id| sockets.contains_key(id))?;
    let prefix = safe(&g)?;
    let base = safe(nginx)?;
    let config = format!(
        r#"worker_processes 1;
daemon off;
worker_shutdown_timeout 3s;
error_log "{prefix}/error.log" warn;
pid "{prefix}/master";
events {{ worker_connections 512; }}
http {{
    include "{base}/conf/mime.types";
    access_log off;
    log_format activity '$status $request_time $upstream_response_time';
    map "$status:$request_time" $diagnostic {{
        default 0;
        ~^(499|5..) 1;
        ~^[0-9]+:([2-9]|[1-9][0-9]+)\. 1;
    }}
    client_body_temp_path body;
    proxy_temp_path proxy;
    fastcgi_temp_path fastcgi;
    scgi_temp_path scgi;
    uwsgi_temp_path uwsgi;
    keepalive_timeout 5;
    map $http_upgrade $connection_upgrade {{ default upgrade; '' close; }}
    include "{prefix}/sites.conf";
}}"#
    );
    let cfg = g.join("nginx.conf");
    fs::write(&cfg, config)?;
    let args = vec![
        strpath(&nginx.join("sbin/nginx")),
        "-p".into(),
        prefix,
        "-c".into(),
        strpath(&cfg),
    ];
    checked(Command::new(&args[0]).args(&args[1..]).arg("-t"))?;
    Ok(Unit::new(&g, &Vars::new(), args))
}
pub fn serve(h: &Path, d: &Path, session: &Session, port: u16) -> Result<()> {
    let Session {
        root,
        spec: s,
        env,
        versions: v,
        ports,
        ..
    } = session;
    let web = s.web.as_ref().unwrap();
    let nginx = runtime::path(h, v, "nginx")?;
    let dir = safe(d)?;
    let mut upstream = String::new();
    let mut body = format!(
        "listen 127.0.0.1:{port}; server_name 127.0.0.1; access_log \"{dir}/activity.log\" activity; access_log \"{dir}/requests.log\" activity if=$diagnostic; location ~ /\\. {{ return 404; }}\n"
    );
    if session.spec.restricted {
        body += "location ~* /auth\\.json$ { return 404; }\n";
    }
    if web.kind == "proxy" {
        File::create(d.join("proxy"))?;
        let upstream = ports[web.process.as_ref().unwrap()];
        body += &format!(
            "location / {{proxy_pass http://127.0.0.1:{upstream}; proxy_http_version 1.1; proxy_set_header Host $http_host; proxy_set_header Upgrade $http_upgrade; proxy_set_header Connection $connection_upgrade;}}"
        );
    } else {
        let doc = spec::inside(root, web.root.as_deref().unwrap_or(Path::new(".")))?;
        body += &format!("root \"{}\";\n", safe(&doc)?);
        if web.kind == "php-fpm" {
            let php = runtime::path(h, v, "php")?;
            let sock = d.join("php.sock");
            ensure!(
                sock.as_os_str().len() < 104,
                "INVALID_PATH: Shorten ESFUMO_HOME for Unix sockets"
            );
            let path = d.join("fpm.conf");
            let activation = wake::nginx(h, d, session)?;
            let scan = d.join("fpm-ini");
            fs::create_dir_all(&scan)?;
            let cache = web.opcache.unwrap_or(true);
            let revalidate = web.revalidate_after.unwrap_or(0);
            let keys = if web.pool_group.is_some() {
                10000
            } else {
                2000
            };
            // PHP 8.5 links OPcache into PHP. Older packages ship it separately.
            let module =
                if cache && semver::Version::parse(&v["php"])? < semver::Version::new(8, 5, 0) {
                    "zend_extension=opcache.so\n"
                } else {
                    ""
                };
            let file_settings = if web.opcache_file_only == Some(true) {
                format!(
                    "opcache.file_cache=\"{dir}/opcache\"\nopcache.file_cache_only=1\nopcache.file_cache_consistency_checks=1\n"
                )
            } else {
                String::new()
            };
            fs::write(
                scan.join("esfumo.ini"),
                format!(
                    "{module}opcache.enable={}\nopcache.interned_strings_buffer=1\nopcache.max_accelerated_files={keys}\nopcache.validate_timestamps=1\nopcache.revalidate_freq={revalidate}\nopcache.file_update_protection=2\nopcache.jit=disable\n{file_settings}",
                    u8::from(cache)
                ),
            )?;
            // Apple SQLite can call os_log after FPM forks, before libdispatch is safe to use.
            let mut env = env.clone();
            profile::extensions(session, d, &mut env)?;
            env.entry("MallocSpaceEfficient".into())
                .or_insert_with(|| "1".into());
            let mut paths: Vec<_> = std::env::split_paths(&env["PHP_INI_SCAN_DIR"]).collect();
            paths.push(scan);
            env.insert(
                "PHP_INI_SCAN_DIR".into(),
                std::env::join_paths(paths)?.to_string_lossy().into(),
            );
            env.insert(
                "DYLD_LIBRARY_PATH".into(),
                strpath(&runtime::path(h, v, "sqlite-src")?),
            );
            let mut fpm = Unit::new(
                root,
                &env,
                vec![
                    strpath(&php.join("sbin/php-fpm")),
                    "-y".into(),
                    strpath(&path),
                    "-F".into(),
                ],
            );
            if session.spec.restricted {
                // Keep OPcache locks private. A system launcher strips DYLD_*.
                fpm.argv.extend([
                    "-d".into(),
                    format!("opcache.lockfile_path={}", d.join("tmp").display()),
                ]);
                fpm.argv.splice(
                    ..0,
                    [
                        "/usr/bin/env".into(),
                        format!("DYLD_LIBRARY_PATH={}", env["DYLD_LIBRARY_PATH"]),
                    ],
                );
                fpm.argv = isolation::wrap(session, d, fpm.argv)?;
            }
            if activation.is_empty() {
                profile::configure(h, d, session)?;
                let pid = fpm.launch(d, "php")?;
                ready(pid, || sock.exists())?;
            } else {
                wake::prepare(h, d, &fpm)?;
            }
            let pool = &session.id;
            upstream = format!(
                r#"upstream {pool} {{ server "unix:{dir}/php.sock"; keepalive 1; keepalive_timeout 500ms; }}"#
            );
            body += &activation;
            // Keep the gateway's internal wake marker usable when /tmp is a symlink.
            let links = if session.spec.restricted {
                "disable_symlinks on; "
            } else {
                ""
            };
            body += &format!(
                r#"index index.php index.html;
location / {{{links}try_files $uri $uri/ /index.php?$query_string;}}
location ~ \.php$ {{ {links}try_files $uri =404; {wake_check}
    fastcgi_buffers 8 16k;
    fastcgi_buffer_size 32k;
    fastcgi_max_temp_file_size 0;
    include "{}/conf/fastcgi.conf"; fastcgi_keep_conn on; fastcgi_pass {pool}; }}"#,
                safe(&nginx)?,
                wake_check = if activation.is_empty() {
                    ""
                } else {
                    "auth_request /_esfumo_wake;"
                }
            );
        } else {
            body += "index index.html; disable_symlinks on; location ~* \\.php$ {return 404;}";
        }
    }

    let site = h
        .join("gateway")
        .join(format!("{}.site", env["ESFUMO_SESSION"]));
    let temp = tempfile::NamedTempFile::new_in(h.join("gateway"))?;
    fs::write(temp.path(), format!("{upstream}\nserver {{ {body} }}"))?;
    {
        let _lock = lock(h, "gateway")?;
        temp.persist(&site)?;
    }
    wait_bound(h, d)?;
    if let Some(uri) = web.health.as_deref() {
        let watcher = identity(&h.join("watcher.pid")).context("Missing watcher")?;
        ready(watcher, || probe(port, Some(uri)))?;
    }
    Ok(())
}
// A stale marker from a dead watcher is not proof of port ownership.
pub fn wait_bound(home: &Path, dir: &Path) -> Result<()> {
    let started = Instant::now();
    loop {
        if let Ok(err) = fs::read_to_string(dir.join("bind.error")) {
            bail!("PORT_BUSY: {err}");
        }
        if let Ok(owner) = read_json::<Identity>(&dir.join("bound"))
            && owner.alive()
            && identity(&home.join("watcher.pid")) == Some(owner)
        {
            return Ok(());
        }
        ensure!(
            started.elapsed().as_secs() < 5,
            "START_TIMEOUT: Gateway did not reserve the port"
        );
        monitor::notify(home);
        pause(3);
    }
}
pub fn remove(h: &Path, id: &str) -> Result<()> {
    let g = h.join("gateway");
    let file = g.join(format!("{id}.site"));
    if !file.exists() {
        return Ok(());
    }
    let _guard = lock(h, "gateway")?;
    fs::remove_file(file)?;
    if !publish_sites(&g, |id| {
        !h.join("sessions").join(id).join("bind.error").exists()
    })? {
        stop_all(&g)?;
    }
    monitor::notify(h);
    Ok(())
}
pub fn container_available() -> bool {
    std::env::var_os("HOME").is_some_and(|home| {
        let socket = PathBuf::from(home).join(".orbstack/run/docker.sock");
        Path::new("/usr/local/bin/docker").is_file()
            && std::os::unix::net::UnixStream::connect(socket).is_ok()
    })
}
pub fn require_container() -> Result<()> {
    ensure!(
        container_available(),
        "CONTAINER_UNAVAILABLE: OrbStack is offline"
    );
    Ok(())
}
pub fn docker(
    h: &Path,
    session: &Session,
    cwd: &Path,
    env: &Vars,
    cmd: &[String],
    port: Option<u16>,
    name: &str,
) -> Result<(Vars, Vec<String>)> {
    require_container()?;
    let Session { spec: s, root, .. } = session;
    let mut args = vec![
        "/usr/local/bin/docker".into(),
        "--context".into(),
        "orbstack".into(),
        "run".into(),
        "--rm".into(),
        "--init".into(),
        "--name".into(),
        name.into(),
        "--label".into(),
        format!("esfumo={}", env["ESFUMO_SESSION"]),
        "-i".into(),
        "-v".into(),
        format!("{}:/workspace", root.display()),
        "-w".into(),
        format!("/workspace/{}", cwd.strip_prefix(root)?.display()),
    ];
    if let Some(port) = port {
        args.extend(["-p".into(), format!("127.0.0.1:{port}:{port}")])
    }
    let mut host = Vars::from([
        ("HOME".into(), std::env::var("HOME")?),
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
    ]);
    for (k, v) in env {
        if !matches!(
            k.as_str(),
            "HOME"
                | "PATH"
                | "TMPDIR"
                | "PWD"
                | "PHPRC"
                | "PHP_INI_SCAN_DIR"
                | "COMPOSER_CACHE_DIR"
                | "UV_CACHE_DIR"
                | "npm_config_cache"
                | "XDG_CACHE_HOME"
        ) && !k.starts_with("DOCKER_")
        {
            host.insert(k.clone(), v.clone());
            args.extend(["-e".into(), k.clone()]);
        }
    }
    args.push(s.image.clone().context("IMAGE_REQUIRED")?);
    args.extend_from_slice(cmd);
    atomic(
        &h.join("sessions")
            .join(&env["ESFUMO_SESSION"])
            .join(format!("{name}.container")),
        &name,
    )?;
    Ok((host, args))
}
pub fn containers(home: &Path, d: &Path, id: &str) -> Result<()> {
    for entry in fs::read_dir(d)? {
        let p = entry?.path();
        if p.extension().is_none_or(|e| e != "container") {
            continue;
        }
        let name: String = read_json(&p)?;
        ensure!(
            spec::name_ok(&name) && name.starts_with(id),
            "Invalid container name"
        );
        let queue = home.join("pending-containers");
        fs::create_dir_all(&queue)?;
        atomic(&queue.join(name.as_str()), &(id, &name))?;
        fs::remove_file(p)?;
    }
    reap_containers(home)
}
pub fn reap_containers(home: &Path) -> Result<()> {
    let queue = home.join("pending-containers");
    if !queue.is_dir() || fs::read_dir(&queue)?.next().is_none() || !container_available() {
        return Ok(());
    }
    let _guard = lock(home, "container-gc")?;
    for entry in fs::read_dir(&queue)? {
        let p = entry?.path();
        if p.file_name().unwrap().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let (id, name): (String, String) = read_json(&p)?;
        ensure!(
            spec::name_ok(&id) && spec::name_ok(&name) && name.starts_with(&id),
            "Invalid container lease"
        );
        let output = Command::new("/usr/local/bin/docker")
            .args([
                "--context",
                "orbstack",
                "ps",
                "-aq",
                "--filter",
                &format!("label=esfumo={id}"),
                "--filter",
                &format!("name=^/{name}$"),
            ])
            .output()?;
        if !output.status.success() {
            continue;
        }
        for cid in String::from_utf8_lossy(&output.stdout).lines() {
            checked(Command::new("/usr/local/bin/docker").args([
                "--context",
                "orbstack",
                "rm",
                "-f",
                cid,
            ]))?;
        }
        fs::remove_file(p)?;
    }
    Ok(())
}
