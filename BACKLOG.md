# Backlog

Ideias decididas para depois. Cada item diz o problema, o que já sabemos e o que falta decidir.

## Topcoat

### Bundle de assets para qualquer versão do Topcoat

**Problema.** No build Cargo, o oxploy gera a pasta `assets` dos apps Topcoat com o bundler
do `topcoat-asset` que ele traz embutido (hoje 0.11). O formato da etiqueta que o `asset!()`
grava no binário é dessa versão. Um app numa linha incompatível (0.12, por exemplo) recebe
só um aviso no log do deploy, e pode quebrar ao subir se o formato tiver mudado.

**Objetivo.** Funcionar com qualquer versão do Topcoat que o app usar.

**Caminhos já discutidos:**

- **Lista de versões.** O oxploy depende de várias versões do `topcoat-asset` com nomes
  diferentes (`topcoat-asset-011`, `topcoat-asset-012`) e escolhe pela versão no
  `Cargo.lock` do app, que ele já lê. Continua sem precisar do CLI e aceitando
  `--features`, mas cada versão nova do Topcoat é uma dependência a mais.
- **CLI sob demanda.** Na primeira vez que aparece uma versão, o oxploy instala o
  `topcoat-cli` dela (`cargo install topcoat-cli@X --locked`) numa pasta própria e roda
  `topcoat asset bundle`. Funciona com qualquer versão, mas o primeiro deploy fica mais
  lento, precisa de internet e o `topcoat asset bundle` não aceita `--features`.

### Build type "Topcoat"

**Em aberto.** Uma aba "Topcoat" ao lado de "Cargo" e "Script" nas opções de build, para
deixar explícito que o app é Topcoat, em vez de o oxploy detectar pelo `Cargo.lock`.
Abriria espaço para opções próprias do Topcoat, como servir os assets de um CDN.

**A decidir:**

- se a aba "Cargo" continua gerando o bundle sozinha, ou só avisa que o app parece Topcoat;
- como ela se relaciona com o suporte a qualquer versão, acima.

## Docker

A fase 1 (build com Dockerfile, rede por projeto, container publicado em `127.0.0.1`)
saiu na 0.11.0. O que ficou para depois:

### Isolamento entre projetos pelo IP

**Problema.** No Docker Desktop (Docker 29.9.3), um container alcança o container de outro
projeto pelo IP dele na rede do outro projeto (`172.18.0.2:8080`), nos dois sentidos. Pelo
nome, pela variável e pela porta publicada continua bloqueado. A documentação do Docker
diz que redes bridge diferentes ficam isoladas por regras de firewall no host, então pode
ser só do Docker Desktop. De fora do servidor nada muda: só o Caddy entra.

**Já feito.** As docs dizem que um projeto não é uma fronteira de segurança, e que um
servidor deve rodar só apps em que o dono confia.

**Próximo passo.** Repetir o teste num Linux (no servidor de produção, com o ok do dono, ou
numa VM): dois projetos, um container em cada, um chamando o outro pelo IP.

**Se vazar no Linux também:** o instalador, que roda como root, põe uma regra de firewall
uma vez (na cadeia `DOCKER-USER`), e o oxploy passa a criar as redes numa faixa de IPs
fixa coberta por ela. Isso também resolve o limite de cerca de 30 redes que o Docker cria
com a configuração padrão.

### Gateway: container chamando app nativo e o painel

**Problema.** Um container não alcança o `127.0.0.1` da máquina, onde estão os apps nativos
do projeto e o MCP do painel (`OXPLOY_MCP_URL`). A aba Environment avisa.

**Caminho já discutido:** o oxploy escuta no endereço da máquina dentro da rede do projeto
(o gateway da rede), na mesma porta de cada app nativo, e repassa para `127.0.0.1`.
`oxploy.internal` aponta para esse endereço no `/etc/hosts` do container. O gateway sabe
de que projeto vem a chamada pelo IP de origem, e recusa outro projeto. Um app nativo que
escuta em `0.0.0.0` toma a porta antes do gateway; a tela avisa.

### Links entre projetos

Uma exceção explícita, "o site do Blog pode chamar o API do Shop": uma rede pequena só com
os dois containers, e a variável do API passa a aparecer no Environment do site. Só dentro
da mesma organização.

### CPU e memória do container

A aba Monitoring mede o processo do `docker` CLI, não o container, e avisa. Ler o cgroup do
container (`/sys/fs/cgroup/...`) no Linux dá os números certos, e de quebra o tráfego de
rede por app, já que cada container tem a sua interface.

### Imagem pronta de um registry (fase 2)

Um build "Image", ao lado do "GitHub release": a imagem vem de um registry, como o
ghcr.io, e uma tag nova faz deploy sozinha.

### Telemetria

O relatório de uso não conta os apps em Docker: falta um `apps_built_with_docker` no
oxploy e no site.

## Monitoring

### Tráfego de rede por app

**Problema.** A aba Monitoring de cada serviço mostra CPU, memória e disco, mas não rede.
Rodando direto na máquina, o app usa a rede da própria máquina, e o sistema conta bytes por
interface, não por processo. O Docker consegue contar por container porque cada um tem a
sua própria interface. A página Monitoring do servidor mostra a rede, mas da máquina inteira.

**Objetivo.** Ver, por app, quanto tráfego ele recebe e envia, e de preferência como as
requisições vão: quantas, quantas com erro e em quanto tempo respondem.

**Caminhos já discutidos:**

- **Pelo Caddy (o preferido).** Quando os domínios entrarem, todo o tráfego de um app passa
  pelo Caddy, que já mede por host: requisições, bytes, status e latência. O oxploy lê isso
  e mostra na aba. Para um app web, é mais útil do que bytes de rede. Fica de fora o
  tráfego que o app faz por conta própria, como chamar uma API externa ou um banco remoto.
- **Isolar cada app no Linux** (network namespace, cgroups ou eBPF). Dá números exatos,
  incluindo o tráfego de saída, mas é bem mais trabalho, só funciona no Linux e, no fundo,
  reconstrói parte do Docker.

**A decidir:**

- se os números do Caddy entram na mesma aba Monitoring ou numa aba própria, junto dos
  domínios;
- quanto tempo de histórico guardar, já que hoje tudo fica só 10 minutos em memória.

## Saúde dos apps

### Health check nos services

**Problema.** O oxploy só sabe se o processo do app está vivo. No deploy, ele espera até 30s
a porta aceitar uma conexão TCP e volta ao release anterior se o app sair. Depois disso, ele
só reinicia o app quando o processo cai, esperando de 1s a 5 min entre as tentativas. Um app que
escuta na porta mas responde 500, trava ou entra em deadlock continua "Running", e um release
quebrado que abre a porta substitui um bom no deploy.

**Objetivo.** Cada serviço pode ter um caminho de health check, como `/health`. O oxploy
chama esse caminho:

- no deploy, antes de dar o release como no ar, e volta ao anterior se falhar, como já faz
  quando o app sai;
- de tempos em tempos enquanto o app roda, para mostrar quando ele não está saudável.

**Caminhos já discutidos:**

- **Direto no app, sem passar pelo Caddy.** Um `GET` em `127.0.0.1:{PORT}{caminho}`, que
  não depende de domínio, DNS nem certificado. Passa com qualquer 2xx ou 3xx dentro de um
  tempo limite, como 5s.
- **Configuração na aba General do serviço:** o caminho (vazio desliga, e fica só a checagem
  de porta de hoje), o intervalo, como 30s, e quantas falhas seguidas o deixam "Unhealthy",
  como 3. Um worker, que não escuta em porta nenhuma, fica sem health check.
- **Onde aparece:** no status do serviço, no `list_services` e no `server_status` do MCP. O
  histórico de falhas fica na aba Monitoring.
- **Alimenta os avisos do bot no Telegram, abaixo.**

**A decidir:**

- se começa desligado, ou se tenta `/health` sozinho quando o app responde nele;
- se um app "Unhealthy" é reiniciado sozinho depois de N falhas, e como evitar um loop de
  restarts;
- se a falha do health check no deploy volta ao release anterior ou só avisa, já que hoje um
  app que não abre a porta só gera um aviso;
- quanto histórico guardar: só em memória, como o uso dos últimos 10 minutos, ou no banco.

### Bot no Telegram para acompanhar os serviços

**Problema.** Para saber que um app caiu, que um deploy falhou ou que saiu uma versão nova, é
preciso abrir o painel. Ninguém é avisado.

**Objetivo.** Uma parte do painel para configurar um bot do Telegram que avisa do que
acontece com os serviços e responde perguntas sobre eles, como o status de um app.

**Caminhos já discutidos:**

- **No próprio oxploy.** Os avisos funcionam sem depender de outro app. O oxmate continua
  sendo o assistente de conversa, lendo o oxploy pelo MCP.
- **Configurar sem pedir o chat ID.** A pessoa cria o bot no @BotFather e cola o token no
  painel. Depois manda `/start` para o bot, e o oxploy descobre o chat pelo `getUpdates`. Um
  botão "Send a test message" confirma que funciona. O token é um segredo e fica no banco,
  como a chave da GitHub App.
- **Long polling, sem webhook.** O oxploy pergunta ao Telegram de tempos em tempos. Assim o
  painel não precisa estar acessível pela internet, o mesmo motivo dos previews.
- **Eventos, cada um com um switch:**
  - o app caiu e está reiniciando, ou voltou;
  - o app entrou em "Crashing" (caiu 3 vezes seguidas sem ficar 10 min de pé), com a última
    linha que ele escreveu, que o oxploy já guarda;
  - o health check falhou, ou voltou;
  - um deploy falhou, ou deu certo (opcional);
  - saiu uma versão nova do oxploy;
  - o disco está quase cheio.
- **Sem spam num loop de crash.** Uma mensagem quando o app cai e outra quando ele volta,
  dizendo quantas vezes caiu nesse meio-tempo.

**A decidir:**

- se o bot é do servidor, em Settings, ou de cada organização, que só ouve falar dos próprios
  apps. Os avisos do servidor, como versão nova e disco, são só do super admin;
- se o bot só avisa ou também aceita comandos, como `/status` e `/logs`. Se aceitar, se
  começa só com os de leitura, e como restringir aos chats autorizados;
- se vale desenhar os eventos de um jeito que outros canais, como e-mail, Discord ou um
  webhook, entrem depois sem refazer nada.

## Caddy

### O oxploy cuidar do Caddy sozinho

**Problema.** Hoje o Caddy roda por fora: quem instala o oxploy também instala o Caddy e
deixa ele rodando como serviço da máquina. Para quem quer um binário que faz tudo, é um
passo a mais.

**Objetivo.** Quem instala o oxploy não instalar mais nada.

**Caminho já discutido:** na primeira vez, o oxploy baixa uma versão fixa do Caddy para
`data/caddy`, conferindo o checksum, e inicia ele no grupo de processos dele, como já faz
com os apps: o Caddy sobrevive ao painel reiniciar, e o painel retoma ele quando volta. A
configuração continua indo pela API de admin. Uma variável como `OXPLOY_CADDY` aponta
para um Caddy já instalado, para servidor sem internet ou para quem preferir.

Descartado: rodar o Caddy no Docker. Troca a instalação do Caddy pela do Docker, que é
maior, e um container não alcança os apps em `127.0.0.1` sem rede `host`, que não funciona
igual no Mac.

**A decidir:**

- o que fazer se o Caddy cair enquanto o painel está fora; com o oxploy rodando pelo
  systemd, ele volta em segundos;
- como o Caddy ganha as portas 80 e 443 sem rodar como root, por exemplo com
  `AmbientCapabilities` no serviço do systemd do oxploy.

## Fuso horário

### Passar o fuso das Settings aos apps

**Problema.** O fuso que o super admin escolhe em Settings vale só para o painel: o relógio,
os gráficos, as datas e as marcas que o oxploy escreve nos logs. Os apps continuam no fuso
do sistema, que numa VPS costuma ser UTC.

**Quando.** Junto com as rotinas, as tarefas agendadas dos apps, que precisam de um fuso
para dizer a que horas rodam.

**Caminho.** O oxploy passa `TZ` com o fuso escolhido aos apps, aos builds e aos scripts,
como já passa `PORT`.

**A decidir:**

- se um app que define `TZ` nas variáveis dele ganha do fuso do painel;
- se mudar o fuso reinicia os apps, ou se vale só a partir do próximo start.

## Preview deployments

### Uma cópia do app para cada pull request

**Problema.** A aba Preview deployments de cada serviço existe, mas é só um placeholder.
Para ver uma mudança rodando, hoje é preciso fazer o merge na branch que o serviço
deploya.

**Objetivo.** Cada pull request aberto ganha uma cópia do app no seu próprio subdomínio. O
oxploy refaz o deploy a cada push e apaga a cópia quando o PR fecha.

**Caminho já discutido:**

- **Por PR, não por branch.** Um PR tem início e fim, então o preview é apagado quando ele
  fecha ou é mergeado. Também é a hora em que alguém vai revisar. Por branch, toda `wip`
  ganharia um build e ficaria rodando esquecida.
- **Polling, sem webhook.** A cada 60s o oxploy lista os PRs abertos, como já faz com as
  releases. Assim o painel não precisa estar acessível pelo GitHub.
- **O preview é um serviço filho.** Ele reaproveita o deploy, o runtime, o Caddy, os logs e
  o storage, sem um sistema paralelo. Tem o app name `<app>-pr-<n>` e uma porta própria.
- **Build incremental.** O preview usa o mesmo `CARGO_TARGET_DIR` do serviço principal, o
  que é seguro porque os builds rodam um de cada vez. O deploy de produção sempre passa na
  frente dos previews na fila.
- **Domínio gerado no sslip.io.** Algo como `<app>-pr-<n>.1-2-3-4.sslip.io`. Um domínio
  próprio com wildcard fica para depois.
- **Variáveis herdadas.** O preview copia as variáveis do serviço principal, com uma caixa
  para sobrescrever algumas só nos previews. O app recebe também `OXPLOY_PREVIEW=1` e a URL
  do preview.
- **Storage próprio e vazio.** O banco SQLite nasce zerado, as migrations rodam, e tudo é
  apagado junto com o preview. Copiar o banco de produção colocaria dados reais numa URL
  pública.

**Riscos que definem o desenho:**

- **O código do PR roda no servidor.** O `build.rs` e as macros já executam código no
  build, e o app roda como o usuário `oxploy`. Esse usuário lê o storage dos outros apps e o
  banco do painel, que guarda a chave privada da GitHub App. Por isso só sobem PRs de
  branches do próprio repositório, nunca de fork. Isso importa porque o oxploy é open
  source: num repositório público, qualquer um abre PR de fork.
- **Memória.** Cada preview é mais um processo, e cada push é mais um build. Por isso a
  função começa desligada, com um toggle por serviço, e tem um limite de 3 previews ao
  mesmo tempo. Os PRs além disso esperam como "waiting".

**Fica de fora:**

- **Serviços em modo Release.** Um PR não tem release para baixar. Uma versão futura
  poderia baixar o artifact que o GitHub Actions gera no PR, sem compilar na VPS.

**Precisa mudar:**

- **A GitHub App.** Hoje ela pede só `contents: read` e `metadata: read`. Para listar os
  PRs, precisa de `pull_requests: read`. As apps que já existem precisam aceitar a
  permissão nova no GitHub, uma vez.

**A decidir:**

- os pontos acima, que são recomendações e ainda não foram confirmados;
- se o link do preview aparece no próprio PR, com um comentário ou o botão "View
  deployment" do GitHub. As duas opções precisam de permissão de escrita, então a primeira
  versão mostra o link só no painel.

## Email

### Servidor de e-mail próprio, com resposta pelo Gmail

**Problema.** Uma equipe pequena quer endereços do próprio domínio, como `vendas@` e
`suporte@`, cada um com quem pode acessar. O Google Workspace cobra por usuário, e os
provedores mais baratos costumam oferecer só alias, sem caixas separadas.

**Objetivo.** O oxploy recebe e envia e-mail dos domínios dele, com as caixas e as
permissões no painel. Quem preferir continua lendo e respondendo pelo próprio Gmail.

**Caminho já discutido:**

- **Servidor próprio, sem Stalwart.** O Stalwart faz tudo, mas tem login, contas, HTTP na
  443 e certificados próprios, em paralelo aos do oxploy: integrar seria costurar duas
  plataformas. A tentativa está salva na branch `feat/stalwart-email-server`. O que tornaria
  o Stalwart indispensável é o IMAP, que este desenho dispensa.
- **Sem IMAP.** O IMAP sincroniza uma caixa entre vários aparelhos ao mesmo tempo. É a
  parte cara, e é onde um bug vira e-mail sumido em silêncio. Sem ele, ninguém aponta um
  app de e-mail para o servidor: lê-se no painel ou no Gmail, pelo repasse abaixo.
- **Peças prontas, em MIT/Apache, do próprio Stalwart:** `smtp-proto`, `mail-auth` (SPF,
  DKIM e DMARC), `mail-parser`, `mail-builder` e `mail-send`.
- **Receber.** SMTP na porta 25, só para os domínios cadastrados. Recusa destinatário que
  não existe e confere SPF, DKIM e DMARC. Cada e-mail fica como `.eml` cru no disco, com o
  índice no banco. O `.eml` é o formato padrão: se um dia for preciso IMAP, tudo pode ser
  importado num Stalwart.
- **Ler no painel.** Cada pessoa entra no oxploy e vê as caixas a que tem acesso. O login
  separado por caixa vira permissão por caixa.
- **Repassar para o Gmail e responder por lá:**

  ```
  Cliente ──▶ vendas@portaglobal.com.br ──▶ oxploy guarda (aparece no painel)
                                               │
                                               └──▶ envia para ana@gmail.com
                                                    From:     "Cliente via Vendas" <vendas@portaglobal.com.br>
                                                    Reply-To: r-8f3k2x@portaglobal.com.br

  Ana clica em "Responder" no Gmail ──▶ r-8f3k2x@portaglobal.com.br ──▶ oxploy
                                                                           │
               o oxploy confere quem respondeu e envia para o cliente ◀─────┘
               From: vendas@portaglobal.com.br   (na mesma conversa da mensagem original)
  ```

  O oxploy não repassa o e-mail cru, porque o SPF falharia e ele cairia no spam. Ele envia
  uma mensagem nova do próprio domínio, assinada com o DKIM dele, como o Google Groups faz
  ("Fulano via Grupo"). O `Reply-To` tem um código impossível de adivinhar, ligado àquela
  conversa e àquela pessoa. O cliente só vê `vendas@`. É o mesmo truque do Zendesk e do
  GitHub. O "Enviar como" do Gmail não serve: o Google o remove para contas de fora em
  janeiro de 2027, na web e nos apps.
- **Enviar.** Fila no banco com novas tentativas, assinatura DKIM, busca do MX e entrega. O
  oxploy gera a chave DKIM de cada domínio, mostra os registros de DNS a criar e confere se
  estão certos.
- **Aviso de e-mail novo** pelo bot do Telegram, o item acima.

**Riscos que definem o desenho:**

- **HTML de e-mail no painel.** O painel administra o servidor inteiro, e o HTML vem de
  qualquer pessoa. Renderizar num iframe com `sandbox`, limpar o HTML (o crate `ammonia`)
  e bloquear imagens externas, que servem para rastrear quem abriu.
- **Spam repassado.** Se o oxploy repassar spam para o Gmail, o Gmail aprende que o
  servidor envia lixo, e os e-mails de verdade para clientes no Gmail passam a cair no spam.
  O filtro vem antes do repasse.
- **Resposta forjada.** Uma resposta ao endereço de resposta só vale se vier da pessoa a
  quem ele foi dado, com o DKIM do provedor dela válido. Senão, quem descobrir o código
  envia e-mail como `vendas@`.
- **Entrega.** IP de VPS não tem histórico. PTR, SPF, DKIM e DMARC certos desde o primeiro
  dia. Se o Gmail ou o Outlook recusarem, enviar por um serviço externo, como o SES.

**Limites:**

- Uma conversa nova como `vendas@` só começa pelo painel. Pelo Gmail, só se responde.
- Ficam duas cópias, no painel e no Gmail: marcar como lido num não marca no outro.
- A resposta leva o texto citado e a assinatura pessoal que o Gmail coloca.

**Fica de fora:** IMAP, POP3 e apps de e-mail; CalDAV e CardDAV. Para agenda, dá para criar
uma conta Google com o próprio endereço da caixa, sem Gmail, e usar o Google Agenda de graça.

**Precisa no servidor:**

- **Porta 25.** O oxploy precisa de `CAP_NET_BIND_SERVICE`, com `AmbientCapabilities` no
  systemd, a mesma decisão do item do Caddy.
- **TLS.** Na porta 25 ele é oportunista e aceita até certificado autoassinado, então não
  trava a primeira versão.
- **PTR** do IP apontando para o host de e-mail, no painel do provedor da VPS.
- **Porta 25 de saída** liberada pelo provedor. Muitos bloqueiam.

**Fases:**

1. Testar num subdomínio com o MX apontando para o servidor, sem tocar nos endereços de
   verdade.
2. Receber, ler no painel e avisar no Telegram.
3. Responder e enviar com DKIM, pelo painel e pelo Gmail.
4. Repasses, permissões por caixa e busca.

**A decidir:**

- se as caixas são do servidor ou de cada organização;
- se o domínio de e-mail reaproveita o cadastro de domínios dos apps ou é um cadastro à
  parte;
- quanto filtro de spam a primeira versão precisa. Listas de bloqueio como a Spamhaus têm
  regras de uso;
- se quem lê pelo Gmail precisa entrar no painel alguma vez, ou se o repasse basta.

**Usuários com caixa própria (futuro):** além das caixas compartilhadas, como `vendas@`,
uma pessoa pode virar usuária com login no próprio endereço do domínio, como
`ana@portaglobal.com.br`. Ela é dona da caixa `ana@` e vê também as caixas de que é membro.
Cada usuária precisa de um **endereço de recuperação de fora**, como o Gmail dela: o "esqueci
minha senha" não pode mandar o link para a caixa `ana@`, que ela não consegue abrir sem a
senha. Sem esse endereço, só o super admin redefine a senha.

**Tentativas recusadas e números:** hoje o oxploy guarda no `mail.db` toda mensagem aceita,
sem limpeza automática, mas responde 550 e esquece quem tentou um endereço que não existe.
Guardar duas coisas:

- **Registro das recusas:** quando, IP, remetente, endereço tentado e motivo (caixa que não
  existe, domínio de fora, conexões demais). Por uns 30 dias só: endereço de e-mail é dado
  pessoal (LGPD), e spam gera muita linha.
- **Contadores por dia e por domínio:** aceitas e recusadas por motivo. Poucas linhas,
  ficam para sempre.

No serviço de Email, mostrar "tentaram `contato@` 14 vezes e ela não existe", com um botão
para criar a caixa: revela os endereços que as pessoas esperam que existam. O mesmo registro
mostra ataques de dicionário, um IP testando centenas de nomes, e alimenta o bloqueio no
firewall do item abaixo.

**Proteção da porta 25:** o host de e-mail fica "DNS-only" na Cloudflare, porque o proxy dela
só leva HTTP e HTTPS e ela não aceita MX apontando para nome com proxy. Todo servidor de
e-mail tem o IP público, e o deste já era público pelo painel e pelo sslip.io.

- **Ataque de volume** (Gbps) enche o cano antes de chegar ao oxploy, e derruba os apps e o
  painel junto. Nenhum código na máquina ajuda: só o provedor filtra. Ver o que a Hostinger
  oferece.
- **Ataque de conexões** chega ao oxploy. Hoje: 32 conversas ao mesmo tempo (a 33ª leva
  `421 Too busy`), 10 comandos recusados encerram a conversa, 5 minutos parado encerra,
  mensagem até 10 MB, até 100 destinatários. O ponto fraco: um IP sozinho ocupa as 32
  conversas e para 5 minutos em cada, e o e-mail de verdade fica de fora enquanto isso.
- **O que o e-mail já tem a favor:** quem envia guarda a mensagem e tenta de novo por até
  uns 5 dias. Um ataque atrasa o e-mail, não o perde.

Melhorias, da mais barata para a mais cara:

1. **Limite por IP:** no máximo umas 3 conversas ao mesmo tempo de um mesmo IP.
2. **Quem fala antes da hora:** atrasar a saudação `220` alguns segundos e encerrar quem
   mandar comando antes dela, como fazem os robôs de spam (o *postscreen* do Postfix).
3. **Bloqueio no firewall** (nftables) dos IPs com muitas recusas, como o fail2ban, a partir
   do registro de recusas acima. Bloquear no kernel custa menos que no oxploy.
4. **Lista de IPs de spam** (DNSBL, como a Spamhaus) na conexão. A Spamhaus tem regras de
   uso e não responde a consultas feitas por resolvedores públicos, como 1.1.1.1 e 8.8.8.8.

**Segunda assinatura DKIM com Ed25519:** o envio começa só com RSA 2048, a chave que todo
provedor confere (a do próprio Gmail é RSA 2048). A Ed25519 (RFC 8463, de 2018) tem chave
de 44 caracteres no DNS em vez de 392, assinatura de 64 bytes em vez de 256 e é mais rápida,
mas muitos provedores grandes ainda não a conferem. Quem não conhece o algoritmo ignora a
assinatura, então o caminho é assinar com as duas: um segundo seletor no DNS, e a mensagem
leva dois `DKIM-Signature`. Basta uma passar. Fazer quando os grandes conferirem, ou se o
RSA um dia deixar de bastar.
