# G5.2a · 오프라인 원자적 예약

[Issue #78](https://github.com/Kim-Ji-Won/AETHER/issues/78)의 기준 main은 `49702a7459ff890e6ae4ee270ecf5eabf4eb2d28`이다. 이 메모리 모델은 합성 가격·한도로 단일 writer의 비용 예약을 검증한다. 제품 G5와 G9는 **BLOCKED**다. [Gate 0](p2-2b-3-live-integration-preflight.md) · [G5 §6–§11](p2-2b-3-g5-model-cost-preflight.md)

## 호출과 원자성

[예약 모듈](../../apps/desktop/src-tauri/src/agent_text/provider/cost_arithmetic/reservation.rs)은 기존 비공개 test-only [산술 모듈](../../apps/desktop/src-tauri/src/agent_text/provider/cost_arithmetic.rs)의 자식이다. `Book::reserve(request)`는 book 소유의 신뢰된 합성 clock을 읽는다. 요청에는 시각·기간·예약액·guard 옵션이 없다. 최초 성공은 `Reserved(record)`, 기존 결속의 반복은 `Observed(record)`, 실패는 `Rejected(reason)`이다. `observe(attempt)`는 복사한 비용 기록만 반환한다.

- Fixture issuer가 attempt와 operation 두 번호 공간에 양의 일련번호를 하나씩 발급하고 owner/generation을 기록한다. 입장 시 두 번호가 현재 세대에 발급됐는지 확인한다. attempt 키는 전역, operation 점유 키는 (owner, generation, operation)이다. scope·모델·가격/예산/rate 버전·양쪽 cap·operation이 달라지면 같은 금액이어도 기존 기록을 대체할 수 없다.
- 가격은 scope/model/version, 예산과 rate는 각각 scope/version으로 처음 등록한 값과 만료시각을 유지한다. 신규 예약은 현재 선택된 버전만 사용한다. `Prices::reservation_bound`로 계산한 금액과 Ecap을 최초 일·월·창·sequence와 함께 저장한다. 한도가 누락되면 정책 조회가 실패하며, 0으로 명시한 한도는 그대로 검사한다.
- 기존 attempt 조회 뒤 검증된 신규 attempt가 같은 배타적 borrow를 유지한다. 원래 UTC 일·월과 창의 누계에서 다음 값을 계산하고, 여섯 한도와 sequence 검증이 끝난 뒤에만 touched bucket과 인덱스를 반영한다. 거부 시 기존 기록, operation 인덱스, 빈 bucket 유무, 모든 누계와 sequence까지 동일하다. 같은 scope의 정책 버전 변경은 누계를 분할하지 않는다.
- 첫 통제 시험용 진입점은 미정산 기록이 하나라도 있으면 신규 예약을 막는다. 이 단계에서 생성한 모든 기록은 미정산이다. 순수 회계 경합을 시험하는 내부 driver만 검사된 신규 attempt를 복수 확정한다. 결과 타입에는 동의·reader·dispatch permit이 없다. usage·취소·Host terminal로 회계를 변경하는 API도 없다.

## 두 시계와 잠금

UTC 날짜는 신뢰된 fixture의 2024년 1월 1일 00:00 UTC 이후 초에서 유도한다. 달력의 지원 범위는 윤년의 1분기다. 자정 및 월 1일 정각은 새 기간에 속한다. 단조 창은 (scope, epoch, index)로 구분하고 기점과 양의 폭으로 반열린 구간을 계산한다. 과거 기간은 남는다. 합성 최대 전진폭은 harness 설정이다. 실제 clock 신뢰 정책과 허용 오차는 미결정이다.

Clock은 replay·guard·예산 거부 전에도 관찰한다. 역행·불명·epoch 단절·과도한 점프·시간 인덱스 표현 불능은 최초 원인을 유지하는 안전 잠금을 남긴다. 발급 ID·record sequence 고갈, 저장 누계 overflow, 기존 창 체계 변경도 신규 입장을 차단한다. 정상 시각을 다시 관찰해도 잠금은 유지된다. 기존 결속의 관찰은 계속 가능하다. 가격 산술 오류·정책 누락/만료·일반 한도 초과는 해당 요청만 거부한다. 이 구분은 [G3의 연속성 전제](p2-2b-3-g3-offline-revocation.md) 및 [G6의 기록 최소화](p2-2b-3-g6-data-minimization-retention.md)와 양립한다.

## 수용 기준과 실행 증거

아래 결과는 macOS에서 실행한 [집중 테스트](../../apps/desktop/src-tauri/src/agent_text/provider/cost_arithmetic/reservation/tests.rs)의 합성 하위 범위다.

| 기준 | 확인한 결과 |
|---|---|
| A · 정상 예약 | 여섯 한도와 정확히 같은 1건의 변화량은 (1,579,579,1,128,64). 내부 core의 2건 누계는 (2,1158,1158,2,256,128). 양수 Ecap도 고정 |
| B · 한도 | 요청/일/월 각각 578, 창 0요청·127 input·63 output, 동시 위반을 각각 거부. 전체 회계 스냅샷 동일 |
| C · 멱등성/identity | 창·월·정책 만료/교체 후 원래 기록 관찰. 결속 필드별 충돌, operation 재사용, 0·미발급 ID, 이전 owner·generation 거부. 과거 attempt의 ID 계속 점유 |
| D · 경합 | 같은 scope의 남은 일 예산 579에서 A→B, B→A 모두 최초 요청만 성공. 정책 버전 변경 후 기존 누계 보존, 다른 scope 독립 |
| E · 시간 | 월중 자정 및 2월·3월 1일, 같은 tick, W=10에서 tick 9와 10 검증. UTC/tick 역행, epoch·연속성 상실, 큰 점프 및 인덱스 실패 잠금. 정상 clock 재입력 후에도 신규 예약 거부 |
| F · 미정산 | 다른 scope·새 월·새 창과 0원 예약에서도 guard 유지. G5.1의 145 추정액을 관찰한 뒤에도 579 의무액 유지, 434 자동 환불 0 |
| G · 산술/고갈 | 가격·추가 비용 미확인과 단가 곱 overflow는 요청 오류. 일·월·요청·양쪽 token 누계와 sequence·ID의 마지막 값 허용, 다음 증가에서 잠금. 0폭 창과 기존 창 변경 검사 |
| H · 유한 열거 | 단가 0/1/2 × 두 요청 각각 9가지 input/output cap(각 0/1/2) × 32가지 scope·순서·일·창·결속 조합 = **7,776개 trace**. trace마다 4회, **31,104개 전이**. 독립 기준식으로 결과를 예측하고 수락한 고유 기록에서 모든 bucket·인덱스·sequence를 매번 재집계해 대조 |

| macOS 로컬 실행 | 결과 |
|---|---|
| 신규 reservation · 기존 산술 | **23/23 · 21/21 PASS**. 각각 `cost_arithmetic::reservation::tests::`와 `cost_arithmetic::tests::`로 분리 |
| 전체 `cargo test --offline --locked` | **242/242 PASS**. Library 198, binary 42, compile-fail doctest 2 |
| 기존 집중 회귀 | G3 25, Provider 49, Credential/Consent 19, Transport 15, Host/Synthetic 46, Runtime 23 모두 PASS |
| 실제 로컬 TLS loopback | **5/5 PASS** |
| OS network-denied | **216/216 PASS**. 같은 프로필에서 loopback bind 권한 거부를 먼저 확인. loopback을 제외한 Library 193 및 Runtime 23 |
| 정적 검사 | 로컬 Governance 21항목, base 대비 whitespace, 상대 링크, 민감정보 패턴, 4파일 범위, G5.1 산술/기존 21개 시험 및 Cargo manifest·lockfile 불변 |

재현은 저장소 루트에서 pinned Node 및 LICENSE를 `python3 -B scripts/prepare_node_sidecar.py --verify-only`로 확인한 뒤 `cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml --offline --locked`를 실행한다. 집중 시험은 같은 명령에 `--lib`와 위 필터를 붙인다. 네트워크 차단 시험은 빌드된 시험 실행 파일을 `sandbox-exec -p '(version 1)(allow default)(deny network*)'`로 실행한다. Library에는 `--skip loopback`, binary에는 `agent_runtime::tests::`를 전달한다. TLS 5개는 로컬 peer를 허용한 별도 실행이다. 전체·집중·격리 시험에는 중복이 있다.

## 제품 경계와 보존

G5-T01~T04의 기존 산술과 G5-T06·T07·T08·T12의 메모리 하위 범위만 검증했다. G5-T05·T09~T11, Frontend·Typecheck·packaged GUI·signed release는 **NOT_RUN**이다. 과거 Linux TLS 포함 153 PASS / 1 FAIL 기록은 유지한다. 실제 다중 thread/process 경쟁, DB 원자성, durable commit·ACK·복구, 정산·환불, Host 전송은 검증 범위 밖이다. 제품 G3 journal과 G4 Native Consent는 NOT_IMPLEMENTED, G6 제품 정책은 OPEN DECISION이다. `ProviderDisabled`·`DisabledCredentials` 경계를 유지한다.

P0 두 브랜치와 스냅샷 및 기존 manifest의 기록값을 읽기 전용으로 대조했다. 이전 checkout 경로에서 고정 앱·실행 파일·원본 289개·추가 64/14/48개와 manifest 실물을 확인할 수 없어 **UNAVAILABLE**이다. E5b/E5c PARTIAL, E5d ADR PROPOSED, 전역 Runtime 미선정이다. P1 복구 후보 8개·11개와 Visual Lab 소스 10개·Git 시각 자료 25개는 Git 객체로 확인했다. G5.2a 검증의 최초 관찰에서는 ZIP을 포함한 별도 검토 자료 22개가 모두 dataless였다. 최종 관찰에서는 폴더 내 자료 21개가 **METADATA_ONLY**였고, ZIP 1개는 이전 경로에서 **UNAVAILABLE**이었다. 변동 원인은 미확정이다. 누락 checkout 3곳·과거 앱 번들 전체의 원본 동일성은 미확인이다.

복구가 필요하면 독립 검토 후 이 4파일 변경만 되돌리는 별도 승인 PR을 사용한다. 제품 데이터 migration은 없다.
