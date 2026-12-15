# gajibot

[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/kiwiyou/gajibot-discord/badge)](https://scorecard.dev/viewer/?uri=github.com/kiwiyou/gajibot-discord)

## 명령어 일람

- `d/D <검색어>`, `/daum <검색어>`

[다음 사전]에서 `<검색어>`를 검색합니다. 가장 관련성 있는 하나의 항목이 임베드로 표시됩니다. 현재 영어사전/영영사전/한국어사전/일본어사전을 지원합니다. `/daum`은 계정에 앱을 설치하면 DM이나 봇이 없는 다른 서버에서도 사용할 수 있습니다.

- `/typst`

테마(`dark`/`white`/`transparent`, 기본 `dark`; `transparent`는 기본 검은색 글씨 사용)와 너비(`default` 300pt 줄바꿈 / `auto` 내용에 맞춤)를 선택하고 [Typst] 코드를 입력할 수 있는 대화상자를 엽니다. 제출하면 렌더링한 이미지(WebP, 내용 크기에 맞춘 가변 해상도로 작은 내용은 확대됨)가 채널에 공개 게시됩니다. 오류가 발생하면 본인에게만 오류 내용과 함께 이전 선택과 코드로 대화상자를 다시 여는 `Edit` 버튼이 표시됩니다. 계정에 앱을 설치하면 DM이나 봇이 없는 다른 서버에서도 사용할 수 있습니다. [Typst Universe]의 `@preview` 패키지를 사용할 수 있습니다.

## 실행 방법

아래 환경변수를 설정하고 실행합니다.

```
TOKEN=<디스코드 봇 토큰>
DAUM_IDK_EMOJI=<다음 사전 검색 결과가 없을 때 표시되는 이모지>
DAUM_LOADING_EMOJI=<다음 사전 검색 중일 때 표시되는 이모지>
DAUM_MAYBE_URL=<다음 사전 검색어 제안 시 표시되는 이미지 URL>
TYPST_PACKAGE_CACHE_DIR=<Typst 패키지 캐시 디렉토리>
TYPST_FONT_DIR=<추가 폰트 디렉토리 (선택)>
TYPST_MAX_CONCURRENT=<동시 Typst 렌더링 최대 수 (선택, 기본값: CPU 수)>
TYPST_MEMORY_LIMIT_MB=<Typst 렌더링 프로세스 메모리 제한 MB (선택, 기본값: 512)>
```

### Typst 렌더링 요구사항

Typst 렌더링은 렌더링마다 별도 프로세스를 cgroup v2로 격리해 실행합니다.

- Linux cgroup v2 unified 모드가 필요합니다. OpenRC에서는 `/etc/rc.conf`에 `rc_cgroup_mode="unified"`를 설정합니다.
- 봇은 시작 시 자신이 속한 cgroup을 찾아 `bot` 하위 cgroup으로 이동하고, 렌더링마다 `render-*` 하위 cgroup을 만듭니다. 따라서 서비스 cgroup 디렉토리에 쓰기 권한이 필요합니다. root로 실행하면 자동으로 충족되며, `command_user`를 사용한다면 `start_pre`에서 서비스 cgroup 디렉토리의 소유자를 변경합니다.
- OpenRC의 `rc_cgroup_*` 설정으로 서비스 전체 제한을 걸 수 있으며, 렌더링 프로세스도 그 제한 안에서 실행됩니다.
- systemd에서는 서비스 유닛에 cgroup 위임을 설정해야 합니다. `User=`를 사용해도 위임된 cgroup의 소유권은 systemd가 넘겨줍니다.

  ```ini
  [Service]
  Delegate=memory pids cpu
  # (선택, systemd 254+) 처음부터 bot 하위 cgroup에서 시작
  DelegateSubgroup=bot
  # (선택) 서비스 전체 제한, 렌더링 프로세스도 이 안에서 실행됩니다
  MemoryMax=2G
  ```

[다음 사전]: https://dic.daum.net
[Typst]: https://typst.app
[Typst Universe]: https://typst.app/universe
