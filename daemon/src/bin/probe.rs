//! M0 feasibility probe and benchmark: `probe <n> [prefix]`.
//! Joins n offline bots, prints RSS and what each bot sees. With
//! SPAWNER=x,y,z the first bot opens that block and dumps the menu.
use std::time::Duration;

use azalea::{
    BlockPos,
    prelude::*,
    registry::item::components::{CustomName, Lore},
    swarm::prelude::*,
};

#[derive(Clone, Component, Default)]
struct State;
#[derive(Clone, Resource, Default)]
struct SwarmState;

static SPAWNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn cpu_secs() -> f64 {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap();
    let f: Vec<&str> = s.rsplit(") ").next().unwrap().split(' ').collect();
    (f[11].parse::<f64>().unwrap() + f[12].parse::<f64>().unwrap()) / 100.0
}

fn rss_mb() -> f64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    let kb: f64 = s.lines().find(|l| l.starts_with("VmRSS")).unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
    kb / 1024.0
}

#[tokio::main]
async fn main() -> AppExit {
    let n: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(1);
    let prefix = std::env::args().nth(2).unwrap_or("swarm".into());
    println!("rss before join: {:.1} MB", rss_mb());
    let mut b = SwarmBuilder::new().set_handler(handle).set_swarm_handler(swarm_handle);
    for i in 0..n {
        // NAME overrides the generated name of the first bot.
        let name = std::env::var("NAME").ok().filter(|_| i == 0).unwrap_or_else(|| format!("{prefix}{i:02}"));
        b = b.add_account(Account::offline(&name));
    }
    b.join_delay(Duration::from_millis(250)).start("127.0.0.1:25599").await
}

async fn handle(bot: Client, event: Event, _: State) -> anyhow::Result<()> {
    match event {
        Event::Spawn => {
            SPAWNED.store(true, std::sync::atomic::Ordering::SeqCst);
            println!("{} spawned at {:?}", bot.username(), bot.position())
        }
        Event::Disconnect(r) => println!("{} disconnected: {:?}", bot.username(), r.map(|r| r.to_string())),
        Event::ConnectionFailed(e) => println!("{} connection failed: {e:?}", bot.username()),
        _ => {}
    }
    Ok(())
}

async fn swarm_handle(swarm: Swarm, event: SwarmEvent, _: SwarmState) -> anyhow::Result<()> {
    let SwarmEvent::Login = event else { return Ok(()) };
    let hold: u64 = std::env::var("HOLD").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
    let bots: Vec<Client> = swarm.clone().into_iter().collect();
    if std::env::var("ACTOR").is_ok() {
        // stdin script: "sleep <secs>" or a chat line / command
        use tokio::io::AsyncBufReadExt;
        // Login only means the join began; commands need the bot in the world.
        while !SPAWNED.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
        while let Some(l) = lines.next_line().await? {
            match l.strip_prefix("sleep ") {
                Some(n) => tokio::time::sleep(Duration::from_secs_f64(n.parse()?)).await,
                None => bots[0].chat(l),
            }
        }
        // leave time for the last command to be sent
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::process::exit(0);
    }
    let cpu0 = cpu_secs();
    tokio::time::sleep(Duration::from_secs(hold)).await;
    println!("rss with {} bots after {hold}s: {:.1} MB, cpu {:.1}% of one core", bots.len(), rss_mb(), (cpu_secs() - cpu0) / hold as f64 * 100.0);
    for bot in &bots {
        let tab = bot.tab_list()?;
        for p in bot.nearby_players()?.iter() {
            let name = p.uuid().ok().and_then(|u| tab.get(&u).map(|i| i.profile.name.clone()));
            println!("{} sees {:?} at {:?} dist {:.2}", bot.username(), name, p.position()?, p.distance_to_client()?);
        }
    }
    if let Ok(s) = std::env::var("SPAWNER") {
        let v: Vec<i32> = s.split(',').map(|x| x.parse().unwrap()).collect();
        let bot = &bots[0];
        if let Ok(tp) = std::env::var("TP") {
            bot.chat(format!("/tp @s {tp}"));
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        if std::env::var("SETUP").is_ok() {
            bot.chat(format!("/ss give {} zombie 1", bot.username()));
            tokio::time::sleep(Duration::from_secs(1)).await;
            for (i, s) in bot.menu()?.slots().iter().enumerate() {
                if s.is_present() {
                    println!("inventory slot {i}: {:?} x{}", s.kind(), s.count());
                }
            }
            bot.set_selected_hotbar_slot(0);
            let at = |p: BlockPos| bot.world().unwrap().read().get_block_state(p);
            println!("before: floor={:?} target={:?} held={:?}", at(BlockPos::new(v[0], v[1] - 1, v[2])), at(BlockPos::new(v[0], v[1], v[2])), bot.get_held_item()?.kind());
            bot.block_interact(BlockPos::new(v[0], v[1] - 1, v[2]));
            tokio::time::sleep(Duration::from_secs(1)).await;
            println!("after: target={:?} hit={:?}", at(BlockPos::new(v[0], v[1], v[2])), bot.hit_result());
        }
        bot.set_selected_hotbar_slot(8);
        tokio::time::sleep(Duration::from_millis(200)).await;
        match bot.open_container_at(BlockPos::new(v[0], v[1], v[2])).await? {
            None => println!("menu did not open"),
            Some(c) => {
                println!("title: {:?}", c.title().map(|t| t.to_string()));
                for (i, s) in c.contents().unwrap_or_default().iter().enumerate() {
                    if let Some(d) = s.as_present() {
                        let name = d.get_component::<CustomName>().map(|n| n.name.to_string());
                        let lore = d.get_component::<Lore>().map(|l| l.lines.iter().map(|x| x.to_string()).collect::<Vec<_>>());
                        println!("slot {i}: {:?} x{} name={name:?} lore={lore:?}", d.kind, d.count);
                    }
                }
            }
        }
    }
    swarm.exit();
    Ok(())
}
