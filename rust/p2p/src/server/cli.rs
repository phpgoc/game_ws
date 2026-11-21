use std::{env, ffi::OsString};

use anyhow::{Context, bail};

use super::P2P_DEFAULT_PORT;

#[cfg(test)]
mod tests;

pub fn parse_listen_addr() -> anyhow::Result<String> {
    parse_arguments(env::args_os().skip(1))
}

fn argument_value(args: &mut impl Iterator<Item = OsString>, name: &str) -> anyhow::Result<String> {
    args.next()
        .with_context(|| format!("{name} requires a value"))?
        .into_string()
        .map_err(|_| anyhow::anyhow!("{name} must contain valid Unicode"))
}

fn parse_arguments(args: impl IntoIterator<Item = OsString>) -> anyhow::Result<String> {
    let mut host = "0.0.0.0".to_owned();
    let mut port = P2P_DEFAULT_PORT;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--host") => host = argument_value(&mut args, "--host")?,
            Some("--port") => {
                port = argument_value(&mut args, "--port")?
                    .parse::<u16>()
                    .map_err(|error| anyhow::anyhow!("invalid --port: {error}"))?;
            }
            Some(arg) => bail!("unknown argument: {arg}"),
            None => bail!("P2P argument names must contain valid Unicode"),
        }
    }
    Ok(format!("{host}:{port}"))
}
