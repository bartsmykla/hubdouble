use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_auth::Actor;
use hubdouble_git::{GitBuilder, ReadJobs};
use hubdouble_model::{Clock, Config, ManualClock, Timestamp};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry, Reply};
use hubdouble_store::StoreBuilder;
use serde_json::Value;

use crate::octocat::{draw, saying};

struct TickingClock(AtomicI64);

impl Clock for TickingClock {
    fn now(&self) -> Timestamp {
        Timestamp(self.0.fetch_add(1, Ordering::Relaxed))
    }
}

fn answer(path: &str, headers: &HeaderMap, clock: &dyn Clock, config: Config) -> Reply {
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    let mut rest = Registry::new();
    crate::register(&mut Registrar {
        store: &mut builder,
        rest: &mut rest,
        gql: &mut hubdouble_gql::Registry::new(),
        git: &mut git,
        admin: &mut Admin::new(),
    });
    let git = git.build();
    let store = builder.build_with(Arc::new(config));
    let route = rest.route(&Method::GET, path).unwrap();
    let entry = route.entry.unwrap();
    let body = Bytes::new();
    let query = Query::parse("");
    let actor = Actor::Anonymous;
    store
        .view(|tx| {
            let urls = Urls::new(tx.config(), "");
            let read_jobs = ReadJobs::default();
            let mut ctx = Ctx::new(Parts {
                operation_id: entry.operation_id,
                path,
                params: &route.params,
                query: &query,
                headers,
                body: &body,
                actor: &actor,
                repo: None,
                git: &git,
                read_jobs: &read_jobs,
                access: Access::Read(tx),
                clock,
                urls: &urls,
            });
            (entry.handler)(&mut ctx)
        })
        .unwrap()
}

#[test]
fn the_rate_limit_reset_header_is_the_reset_of_the_body_while_the_clock_runs() {
    // Given a clock that moves on by a second at every read, and a signed-in and an anonymous caller
    let clock = TickingClock(AtomicI64::new(Timestamp::SEED.unix()));
    let mut signed_in = HeaderMap::new();
    signed_in.insert("authorization", HeaderValue::from_static("Bearer token"));

    // When each reads the rate limit
    let answers = [
        answer("/rate_limit", &HeaderMap::new(), &clock, Config::default()),
        answer("/rate_limit", &signed_in, &clock, Config::default()),
    ];

    // Then each answer sets the reset header, and it is the reset of `core` and of every other
    // resource with an hour's window in its body, so the handler read the clock once
    for (reply, first_read) in answers.iter().zip([0, 1]) {
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        let reset = Timestamp::SEED.unix() + first_read + 3600;
        assert_eq!(
            reply.headers["x-ratelimit-reset"],
            reset.to_string().as_str()
        );
        assert_eq!(body["resources"]["core"]["reset"], reset);
        assert_eq!(body["resources"]["graphql"]["reset"], reset);
        assert_eq!(body["resources"]["integration_manifest"]["reset"], reset);
        assert_eq!(body["resources"]["search"]["reset"], reset - 3600 + 60);
    }
}

const LIVE_HELLO_THERE: &str = "
               MMM.           .MMM
               MMMMMMMMMMMMMMMMMMM
               MMMMMMMMMMMMMMMMMMM      _____________
              MMMMMMMMMMMMMMMMMMMMM    |             |
             MMMMMMMMMMMMMMMMMMMMMMM   | Hello there |
            MMMMMMMMMMMMMMMMMMMMMMMM   |_   _________|
            MMMM::- -:::::::- -::MMMM    |/
             MM~:~ 00~:::::~ 00~:~MM
        .. MMMMM::.00:::+:::.00::MMMMM ..
              .MM::::: ._. :::::MM.
                 MMMM;:::::;MMMM
          -MM        MMMMMMM
          ^  M+     MMMMMMMMM
              MMMMMMM MM MM MM
                   MM MM MM MM
                   MM MM MM MM
                .~~MM~MM~MM~MM~~.
             ~~~~MM:~MM~~~MM~:MM~~~~
            ~~~~~~==~==~~~==~==~~~~~~
             ~~~~~~==~==~==~==~~~~~~
                 :~==~==~==~==~~
";

const LIVE_ONE_LETTER_BUBBLE: &str = "
               MMM.           .MMM
               MMMMMMMMMMMMMMMMMMM
               MMMMMMMMMMMMMMMMMMM      ___
              MMMMMMMMMMMMMMMMMMMMM    |   |
             MMMMMMMMMMMMMMMMMMMMMMM   | a |
            MMMMMMMMMMMMMMMMMMMMMMMM   |_   |
";

#[test]
fn the_octocat_says_the_words_in_a_bubble_of_their_width() {
    // Given the words of a live `GET /octocat?s=Hello%20there`

    // When the octocat is drawn with them
    let drawn = draw("Hello there");

    // Then it is the live answer, byte for byte
    assert_eq!(drawn, LIVE_HELLO_THERE);
}

#[test]
fn a_bubble_narrower_than_its_tail_has_no_bottom_line() {
    // Given the one letter of a live `GET /octocat?s=a`

    // When the octocat is drawn with it
    let drawn = draw("a");

    // Then the bubble is the live one, whose bottom has only the tail
    assert!(drawn.starts_with(LIVE_ONE_LETTER_BUBBLE));
}

#[test]
fn the_sayings_that_the_clock_picks_are_the_fifteen_of_live_github() {
    // Given fifteen seconds in a row, before and after the epoch
    let seconds = -15..15;

    // When each second picks its saying
    let said: Vec<&str> = seconds.map(|s| saying(Timestamp(s))).collect();

    // Then both rounds give the sayings that 75 live reads of `GET /zen` gave, each once
    assert_eq!(said[..15], said[15..]);
    let mut round = said[..15].to_vec();
    round.sort_unstable();
    assert_eq!(
        round,
        [
            "Accessible for all.",
            "Anything added dilutes everything else.",
            "Approachable is better than simple.",
            "Avoid administrative distraction.",
            "Design for failure.",
            "Encourage flow.",
            "Favor focus over features.",
            "Half measures are as bad as nothing at all.",
            "It's not fully shipped until it's fast.",
            "Keep it logically awesome.",
            "Mind your words, they are important.",
            "Non-blocking is better than blocking.",
            "Practicality beats purity.",
            "Responsive is better than fast.",
            "Speak like a human.",
        ]
    );
}

#[test]
fn the_root_links_to_the_web_origin_only_for_the_settings_page() {
    // Given a server whose web origin is another host than its API
    let config = Config {
        base_url: "http://api.hubdouble.test".to_owned(),
        web_url: "https://web.hubdouble.test".to_owned(),
        ..Config::default()
    };
    let clock = ManualClock::new(Timestamp::SEED);

    // When the API root is read
    let reply = answer("/", &HeaderMap::new(), &clock, config);

    // Then the page of a person's authorizations is on the web origin, as on GitHub, where it
    // is on github.com, and every other link is on the API
    let root: Value = serde_json::from_slice(&reply.body).unwrap();
    let links = root.as_object().unwrap();
    assert_eq!(links.len(), 33);
    for (name, link) in links {
        let link = link.as_str().unwrap();
        if name == "current_user_authorizations_html_url" {
            assert_eq!(
                link,
                "https://web.hubdouble.test/settings/connections/applications{/client_id}"
            );
        } else {
            assert!(
                link.starts_with("http://api.hubdouble.test/"),
                "{name}: {link}"
            );
        }
    }
}
