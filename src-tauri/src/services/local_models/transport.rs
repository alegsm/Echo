use std::{
    io::{Seek, SeekFrom},
    time::Duration,
};

use reqwest::{
    header::{
        HeaderMap, HeaderName, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
        LOCATION, RANGE, TRANSFER_ENCODING,
    },
    Client, StatusCode, Url,
};

use super::{
    files::{Opened, Paths},
    Error, Operation, Result, CHUNK,
};

const MAX_REDIRECTS: usize = 5;
const TOTAL: Duration = Duration::from_secs(60 * 60);

pub(super) struct Download {
    client: Client,
    #[cfg(test)]
    pub loopback: Option<Url>,
    pub available: fn(&std::path::Path) -> Result<u64>,
}

impl Download {
    pub fn new(idle: Duration) -> Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .referer(false)
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_deflate()
            .no_brotli()
            .no_zstd()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(idle)
            .timeout(TOTAL)
            .build()
            .map_err(network)?;
        Ok(Self {
            client,
            #[cfg(test)]
            loopback: None,
            available: super::files::available,
        })
    }
}

fn network(error: reqwest::Error) -> Error {
    if error.is_timeout() {
        Error::Timeout
    } else {
        Error::Network
    }
}

impl Download {
    async fn get(&self, url: Url, offset: u64) -> Result<reqwest::Response> {
        let mut request = self.client.get(url).header(ACCEPT_ENCODING, "identity");
        if offset != 0 {
            request = request.header(RANGE, format!("bytes={offset}-"));
        }
        request.send().await.map_err(network)
    }
}

pub(super) fn allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && matches!(url.host_str(), Some("huggingface.co" | "us.aws.cdn.hf.co"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

fn header(headers: &HeaderMap, name: HeaderName) -> Result<Option<&str>> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(Error::Protocol);
    }
    first
        .map(|v| v.to_str().map_err(|_| Error::Protocol))
        .transpose()
}

fn response_offset(status: StatusCode, headers: &HeaderMap, offset: u64, size: u64) -> Result<u64> {
    let range = header(headers, CONTENT_RANGE)?;
    let start = match status {
        StatusCode::OK if range.is_none() => 0,
        StatusCode::PARTIAL_CONTENT if offset > 0 && offset < size => {
            let expected = format!("bytes {offset}-{}/{size}", size - 1);
            if range != Some(expected.as_str()) {
                return Err(Error::Protocol);
            }
            offset
        }
        _ if !status.is_success() => return Err(Error::Http),
        _ => return Err(Error::Protocol),
    };
    if header(headers, CONTENT_ENCODING)?.is_some_and(|v| !v.eq_ignore_ascii_case("identity")) {
        return Err(Error::Protocol);
    }
    let transfer = header(headers, TRANSFER_ENCODING)?;
    if transfer.is_some_and(|v| !v.eq_ignore_ascii_case("chunked")) {
        return Err(Error::Protocol);
    }
    if let Some(value) = header(headers, CONTENT_LENGTH)? {
        if transfer.is_some()
            || !value.bytes().all(|b| b.is_ascii_digit())
            || value.parse::<u64>().ok() != Some(size - start)
        {
            return Err(Error::Protocol);
        }
    }
    Ok(start)
}

impl Download {
    fn endpoint(&self, op: &Operation) -> Result<Url> {
        #[cfg(test)]
        if let Some(origin) = &self.loopback {
            return Ok(origin.clone());
        }
        Url::parse(&op.model.url()).map_err(|_| Error::Protocol)
    }

    fn validate(&self, url: &Url) -> Result<()> {
        #[cfg(test)]
        if let Some(origin) = &self.loopback {
            return if url.origin() == origin.origin()
                && url.username().is_empty()
                && url.password().is_none()
            {
                Ok(())
            } else {
                Err(Error::Redirect)
            };
        }
        if allowed(url) {
            Ok(())
        } else {
            Err(Error::Redirect)
        }
    }

    fn space(&self, paths: &Paths, required: u64) -> Result<()> {
        if (self.available)(&paths.directory)? < required {
            return Err(Error::Space);
        }
        Ok(())
    }

    async fn request(
        &self,
        op: &Operation,
        paths: &Paths,
        opened: &Opened,
    ) -> Result<reqwest::Response> {
        let mut url = self.endpoint(op)?;
        let offset = opened.stamp.bytes;
        for hop in 0..=MAX_REDIRECTS {
            self.validate(&url)?;
            paths.check(opened, true)?;
            self.space(paths, op.model.bytes - offset)?;
            let reply = op.wait(self.get(url.clone(), offset)).await?;
            if !matches!(reply.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(reply);
            }
            if hop == MAX_REDIRECTS {
                return Err(Error::Redirect);
            }
            let location = header(reply.headers(), LOCATION)?.ok_or(Error::Redirect)?;
            url = url.join(location).map_err(|_| Error::Redirect)?;
        }
        Err(Error::Redirect)
    }

    pub async fn stream(&self, op: &Operation, paths: &Paths, opened: &mut Opened) -> Result<()> {
        tokio::time::timeout(TOTAL, self.receive(op, paths, opened))
            .await
            .map_err(|_| Error::Timeout)?
    }

    async fn receive(&self, op: &Operation, paths: &Paths, opened: &mut Opened) -> Result<()> {
        let mut reply = self.request(op, paths, opened).await?;
        let size = op.model.bytes;
        let mut count = response_offset(reply.status(), reply.headers(), opened.stamp.bytes, size)?;
        if count != opened.stamp.bytes {
            self.space(paths, size)?;
            op.check()?;
            paths.restart(opened)?;
        }
        opened.file.seek(SeekFrom::Start(count))?;
        op.progress(count)?;
        while let Some(chunk) = op
            .wait(async { reply.chunk().await.map_err(network) })
            .await?
        {
            if chunk.len() as u64 > size - count {
                return Err(Error::Overflow);
            }
            for bytes in chunk.chunks(CHUNK) {
                op.check()?;
                paths.append(opened, bytes)?;
                count += bytes.len() as u64;
                if count != opened.stamp.bytes {
                    return Err(Error::Conflict);
                }
                op.progress(count)?;
                #[cfg(test)]
                op.manager.reach(super::Point::Written)?;
            }
        }
        if count != size {
            return Err(Error::Incomplete);
        }
        Ok(())
    }
}
