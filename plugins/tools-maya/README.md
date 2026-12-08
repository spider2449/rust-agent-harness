# tools-maya：RAH 的 Maya 2023+ 工具外掛

在 **RAH → Settings → Features** 打開 **Maya**。Windows 完整版使用隨附的 `runtime\bin\python.exe`，精簡版使用 PATH 上的 Python 3.10 以上版本。Maya 外掛測試使用各版本隨附的 `mayapy.exe`。

## 選擇 Maya 版本

`maya.locate {}` 會列出本機找到的 Maya 與相鄰的 `mayapy.exe`。`executable` 優先回傳目前 Windows 工作階段內已開啟的 Maya 路徑。找不到可讀取的執行中路徑時，依序查找 `RAH_MAYA_EXE`、PATH、`MAYA_LOCATION` 和 Windows 登錄中的 Maya 2023 以上版本。登錄項目從新版開始查找。若完全找不到 Maya，工具會請你提供安裝目錄。把 `MAYA_LOCATION` 設成包含 `bin\maya.exe` 的安裝根目錄的絕對路徑，再重新啟動 RAH。

RAH 預設連上已註冊 `commandportDefault` 的 Maya。沒有 Maya 執行時，RAH 才會使用首選執行檔。若停用過預設入口，可在 Maya 的 Applications 偏好設定恢復並重啟 Maya。

若同時開啟多個版本，`maya.locate` 按 PID 由小到大列出可讀取的執行中版本。要選擇場景操作的目標，請在對應版本的 Script Editor **MEL** 分頁開啟獨立的命名連接埠，再從設好 `RAH_MAYA_PORT_NAME` 的 PowerShell 啟動 RAH。為每個版本使用不同名稱，例如在 Maya 2023 中執行下列指令。

```mel
commandPort -name "rahMaya2023" -sourceType "mel" -securityWarning;
```

```powershell
$env:RAH_MAYA_PORT_NAME = 'rahMaya2023'
```

命名連接埠需先在目標 Maya 登錄。呼叫 `maya.session {}` 核對連上的 Maya、API、Python、Qt 版本、執行檔及場景路徑，再開始修改場景。用完可在 Maya 執行 `commandPort -name "rahMaya2023" -close;`。Maya 顯示核准視窗時，只允許預期的指令。[Autodesk commandPort 文件](https://help.autodesk.com/cloudhelp/2026/ENU/Maya-Tech-Docs/CommandsPython/commandPort.html)

## 場景操作

可以對模型說「建立名為 box 的方塊，移到世界座標 (3, 2, 0)，再查出它的位置。」依序呼叫 `maya.create`、`maya.move`、`maya.inspect`，用上一步回傳的實際名稱或完整路徑。操作既有場景時，先以 `maya.list` 找到物件。

| 工具 | 輸入範例 | 用途 |
| --- | --- | --- |
| `maya.create` | `{"shape":"cube","name":"box"}` | 建立方塊、球、圓柱、平面或圓錐。結果陣列的第一項是 Maya 實際採用的名稱。 |
| `maya.move` | `{"node":"box","x":3,"y":2,"z":0}` | 設定世界座標的絕對位置。若有同名物件，使用完整路徑。 |
| `maya.rotate` | `{"node":"box","x":0,"y":30,"z":0}` | 設定絕對世界旋轉，沿用場景的角度單位。 |
| `maya.scale` | `{"node":"box","x":2,"y":1,"z":1}` | 設定各軸的局部縮放倍率。 |
| `maya.list` | `{"scope":"selection"}` | 列出選取的 transform 完整路徑；用 `scene` 查整個場景。 |
| `maya.inspect` | `{"node":"box"}` | 查完整路徑、世界位置、世界旋轉、局部縮放和 shape 路徑。遇到同名物件時，改用 `maya.list` 回傳的完整路徑。 |
| `maya.select` | `{"node":"\|group1\|box"}` | 選取指定 transform，取代原先的選取，並回傳實際選取的完整路徑。 |
| `maya.help` | `{"command":"xform"}` | 向已安裝的 Maya 查詢 MEL 命令旗標。 |
| `maya.eval_mel` | ``{"mel":"string $v = `about -version`; print($v);"}`` | 直接傳入 Script Editor 的 MEL 原始碼。變數與反引號沿用 MEL 語法，字串只需按 JSON 規則轉義。 |
| `maya.eval_python` | `{"python":"import MetalFkikSwitch\nprint(MetalFkikSwitch.__file__)"}` | 在 Maya 的 Python 環境執行程式碼。匯入的模組與變數可在同一個 Maya 工作階段繼續使用。 |
| `maya.python_paths` | `{"module":"MetalFkikSwitch"}` | 查詢 Maya 的 `sys.path`、模組載入狀態及 `__file__`。傳入 `{}` 可單查搜尋路徑。 |

`maya.eval_mel` 和 `maya.eval_python` 回傳原始碼、`result`、`stdout` 和 `stderr`。例如 MEL 的 `about -version;` 會把版本放在 `result`，上表的 `print` 範例則把版本放在 `stdout`。Python 單一運算式會回傳其值，多行陳述式回傳 `null`，可用 `print` 輸出所需資料。執行失敗時，工具錯誤訊息包含 traceback 及已擷取的輸出。`maya.python_paths` 只查已載入的模組，尚未載入時會回傳 `loaded: false` 和 `file: null`。

範例設定允許查詢，修改場景和執行自訂 MEL 或 Python 需經 RAH 確認。本機其他程式也能連線到 command port，Maya 會顯示連線指令的核准視窗。請只允許預期的指令。若執行中斷或報錯，先查場景再決定下一步，部分指令可能已生效。

## 場景檢查、材質與動畫

| 工具 | 輸入範例 | 用途 |
| --- | --- | --- |
| `maya.scene_info` | `{}` | 讀取場景路徑、未儲存變更、場景單位、向上軸、目前影格與播放範圍。 |
| `maya.scene_nodes` | `{"node_type":"mesh","limit":20}` | 分頁列出 DAG 完整路徑、直接父節點與節點類型。同一個 instance 的不同路徑各自列出。 |
| `maya.mesh_info` | `{"node":"box"}` | 查詢頂點、邊、面、三角面及 UV 數量。若 transform 下有多個網格，傳入指定 shape 的完整路徑。 |
| `maya.materials` | `{}` | 分頁列出材質、類型與其 shading groups。 |
| `maya.create_material` | `{"name":"red","r":1,"g":0.15,"b":0.05}` | 建立 Lambert 材質與 shading group。RGB 各通道介於 0 和 1。 |
| `maya.assign_material` | `{"node":"box","shading_group":"redSG"}` | 將指定 shading group 套用到整個網格，使用上一步回傳的實際名稱。 |
| `maya.set_playback_range` | `{"start":1,"end":48}` | 設定播放範圍，包含起訖影格。 |
| `maya.set_current_frame` | `{"frame":12}` | 跳到指定影格，可用小數表示子影格。 |
| `maya.set_keyframe` | `{"node":"box","channel":"translateY","frame":12,"value":5}` | 設定一個局部位移、旋轉或縮放通道的關鍵影格。 |
| `maya.keyframes` | `{"node":"box","channel":"translateY"}` | 分頁查詢指定通道的關鍵影格和值。 |

分頁結果含有 `items`、`total`、`offset`、`next_offset`。預設每頁 50 筆，可用 `limit` 調整至 1–100 筆。查下一頁時保留原本的篩選條件並將 `next_offset` 傳入 `offset`，直到回傳 `null`。查詢中若場景有變動，從第一頁重新查詢。

例如要做彈跳動畫，建立球體後在第 1、12、24 幀把 `translateY` 分別設為 0、5、0。用 `maya.keyframes` 核對三個鍵，再設定播放範圍。場景與節點查詢、材質和關鍵影格工具參考了 [dcc-mcp-maya 工具指南](https://github.com/dcc-mcp/dcc-mcp-maya/blob/main/docs/guide/mcp-tools.md)。

## 屬性、階層與網格編輯

| 工具 | 輸入範例 | 用途 |
| --- | --- | --- |
| `maya.get_attribute` | `{"node":"box","attribute":"translateY"}` | 讀取單一屬性的值、類型與鎖定狀態。查詢 shape 屬性時傳入 shape 路徑。 |
| `maya.group_nodes` | `{"name":"assembly","nodes":["\|box","\|ball"]}` | 將最多 16 個 transform 放進場景根層的新群組，保留當下的世界變換。回傳群組及直接子節點的實際路徑。 |
| `maya.reparent_node` | `{"node":"\|box","parent":"\|assembly"}` | 重設非 instance transform 的父節點，保留當下的世界變換。省略 `parent` 即移到場景根層。用回傳的路徑繼續操作。 |
| `maya.extrude_faces` | `{"node":"box","faces":[0,1],"distance":0.5,"divisions":2}` | 沿面的局部 Z 軸擠出，距離使用場景單位，預設一段。 |
| `maya.bevel_edges` | `{"node":"box","edges":[0,1],"fraction":0.2,"segments":2}` | 對指定邊倒角，寬度採 Maya 的比例模式，預設一段。 |

面與邊的索引從 0 開始，每次最多 64 個。擠出與倒角保留目前的選取，並回傳網格路徑與 Maya 建立的 construction history。共用該 mesh shape 的 instances 會一併更新。這些操作參考 [PatrickPalmer/MayaMCP](https://github.com/PatrickPalmer/MayaMCP)。

## UV 檢查

| 工具 | 輸入範例 | 用途 |
| --- | --- | --- |
| `maya.uv_info` | `{"node":"box"}` | 分頁列出指定網格實例可用的 UV set、各 set 的 UV 與 shell 數量，以及目前使用的 set。 |
| `maya.uv_check` | `{"node":"box","uv_set":"map1","tile_u":1,"tile_v":0}` | 回報缺少 UV、無效座標、零面積、超出指定 tile 或重疊的面。每筆包含從 0 開始的面索引和問題類型。 |

省略 `uv_set` 時使用網格目前的 UV set。tile 預設為 `(0, 0)`，覆蓋 U、V 各自的 0 到 1 範圍，邊界也算在 tile 內。`(1, 0)` 對應 UDIM 1002。`uv_check` 的問題總數涵蓋整個網格，`items` 可用 `offset` 和 `limit` 翻頁。重疊判斷使用 Maya 內建工具，適用於目前的 UV set。指定其他 set 時，`overlap_status` 回傳 `requires_current_uv_set`，重疊數為 `null`。 [Autodesk polyUVOverlap 文件](https://help.autodesk.com/cloudhelp/2023/ENU/Maya-Tech-Docs/CommandsPython/polyUVOverlap.html)

## 蒙皮診斷

| 工具 | 輸入範例 | 用途 |
| --- | --- | --- |
| `maya.skin_info` | `{"node":"characterMesh"}` | 列出網格的 skinCluster。只有一個結果時，自動讀取該 cluster 的設定，並分頁列出影響物件的完整 DAG 路徑。 |
| `maya.skin_check` | `{"node":"characterMesh","max_influences":4}` | 檢查已綁定頂點的權重，回報零權重、總和與 1 相差超過 `0.00001`、無效權重，或正權重影響數超限的頂點。 |
| `maya.skin_weights` | `{"node":"characterMesh","vertex":12}` | 用 `skin_check` 回傳的頂點索引查明細。回傳權重總和，並按權重由高到低分頁列出非零權重與影響物件的完整 DAG 路徑。 |
| `maya.skin_normalize_preview` | `{"node":"characterMesh","vertices":[12,19]}` | 唯讀預覽最多 64 個指定頂點的正規化。`vertices` 回傳各頂點的狀態與前後總和，`items` 可分頁查看非零權重的前後數值。 |
| `maya.skin_normalize_apply` | 傳入原先預覽的 `node`、`vertices`、`preview_id`，有指定 `skin_cluster` 時也一併傳入。 | 寫入目前仍相符的預覽。整批套用可用一次 Maya Undo 復原。 |
| `maya.skin_prune_preview` | `{"node":"characterMesh","vertices":[12,19],"max_influences":4}` | 唯讀預覽超限頂點的裁剪。`vertices` 列出前後影響數，`items` 列出前後權重，`after: 0` 表示該影響權重會被移除。 |
| `maya.skin_prune_apply` | 傳入裁剪預覽的 `node`、`vertices`、`preview_id`，有指定 `skin_cluster` 或 `max_influences` 時也一併傳入。 | 寫入仍相符的裁剪預覽。整批裁剪可用一次 Maya Undo 復原。 |

網格有多個 skinCluster 時，用 `skin_cluster` 指定要檢查的名稱。省略 `max_influences` 時沿用 cluster 的 `maxInfluences` 設定。診斷讀取儲存的權重，Maya 在 Post 模式會於變形時計算正規化權重。`items` 可以分頁，每筆結果包含 cluster 上的頂點索引、權重總和與正權重的影響數。問題總數涵蓋全部已綁定的頂點。 [Autodesk MFnSkinCluster 參考](https://help.autodesk.com/cloudhelp/2023/ENU/MAYA-API-REF/cpp_ref/class_m_fn_skin_cluster.html) · [Maya 權重正規化模式](https://help.autodesk.com/cloudhelp/2023/ENU/Maya-CharacterAnimation/files/GUID-2E292C8A-388A-4E77-B42D-165F1C9E1E5F.htm)

正規化預覽保留已鎖定的影響權重，依現有比例縮放未鎖定的權重，使總和為 1。零權重、負值、非有限數值、未綁定頂點和鎖定權重無法湊足總和的情況，都會回傳原因。可用 `offset`、`limit` 翻閱權重明細，每頁都附上全部指定頂點的摘要。 [Maya skinCluster 權重鎖定](https://help.autodesk.com/cloudhelp/2024/ENU/Maya-Tech-Docs/Nodes/skinCluster.html)

套用是一項寫入操作，需要 Maya Undo 處於啟用狀態，而且全部指定頂點的預覽狀態須為 `ready` 或 `unchanged`。套用前會核對場景、綁定目標、指定頂點的原始權重與影響物件的鎖定狀態。權重或鎖定發生變動後，請重新取得 `preview_id`。 [Maya Undo 文件](https://help.autodesk.com/cloudhelp/2025/ENU/Maya-Tech-Docs/CommandsPython/undoInfo.html)

裁剪預覽優先保留有正權重的鎖定影響物件，再以權重由高到低填滿剩餘名額。同權重時依完整 DAG 路徑排序。保留的未鎖定權重按原比例縮放，已在上限內的頂點維持原值。鎖定影響數已超限，或裁剪後沒有可分配剩餘權重的影響物件時，會逐頂點回報原因。省略 `max_influences` 時使用該 skinCluster 的設定。裁剪套用會一併核對有效的影響數上限及預覽類型。 [Maya 影響數與權重鎖定](https://help.autodesk.com/cloudhelp/2023/ENU/Maya-CharacterAnimation/files/GUID-9B2EF2CB-25AF-431D-8A53-62311A08B9ED.htm)

## 出檔前檢查

用 `maya.asset_preflight {"node":"characterMesh","skin_mode":"required","max_influences":4}` 一次檢查網格的 UV 和蒙皮。也可指定 `uv_set`、`tile_u`、`tile_v` 和 `skin_cluster`。`skin_mode` 預設為 `auto`，適用於靜態網格。角色網格可用 `required` 把缺少 skinCluster 列為問題。

`uv` 和 `skin` 各自回傳問題總數與範例，`limit` 控制每項檢查的範例數。`status` 回傳 `passed`、`issues_found` 或 `incomplete`。`complete` 會標明檢查是否完整，即使已經找到其他問題。檢查非目前使用的 UV set 時，重疊檢查仍需另行確認。網格有多個 skinCluster 時，請指定其中一個。完整的問題清單可用 `maya.uv_check` 和 `maya.skin_check` 分頁查看。

用 `maya.export_fbx {"node":"characterMesh","file":"C:/work/character.fbx","skin_mode":"required"}` 匯出一個網格。工具在同一次呼叫中重新執行 UV 與蒙皮檢查，結果為 `passed` 才寫檔。支援靜態網格，以及使用單一 skinCluster 和骨節影響物件的蒙皮網格。會按需載入 Maya 隨附的 FBX 外掛，匯出網格及蒙皮所需的骨節。請指定既有目錄下的新 `.fbx` 檔名。工具會暫存匯出結果，完成後才移至目的路徑，並還原 Maya 選取與 FBX 匯出設定。 [Autodesk FBX 匯出命令](https://help.autodesk.com/cloudhelp/2024/ENU/Maya-Interoperability/files/GUID-6CCE943A-2ED4-4CEE-96D4-9CB19C28F4E0.htm)

批次作業可用 `maya.asset_preflight_batch {"assets":[{"node":"crate"},{"node":"characterMesh","skin_mode":"required"}]}`，或用 `maya.export_fbx_batch {"assets":[{"node":"crate","file":"C:/work/crate.fbx"},{"node":"characterMesh","file":"C:/work/character.fbx","skin_mode":"required"}]}`。每次最多 16 個資產，每個項目可各自指定 UV 和蒙皮選項。結果按照輸入順序回傳，並附上各狀態的總數。每個資產的 UV 和蒙皮各保留最多 5 筆問題範例，問題總數仍涵蓋完整檢查。共用目的檔的項目會全部被拒絕，其餘項目照常處理。

## 開發與測試自己的 Maya 外掛

要在操作後檢查控制器、材質或模型，用 `maya.capture_viewport {}` 擷取目前的 Maya 3D 視口。可傳入 `{"panel":"modelPanel4","max_size":512}` 指定面板與影像長邊上限。預設上限是 768 像素，縮放會保留比例。工具回傳 PNG、相機和尺寸，不需儲存場景。Web UI 和支援影像的模型可直接讀取圖片。請在 Maya 桌面版的可見視口上使用，`mayapy` standalone 沒有可擷取的視口。

外掛載入失敗時，可用 `maya.doctor {"plugin":"C:/work/rah_hello.py","module":"my_dependency"}` 查安裝、連線和相依模組。兩個欄位都可省略。工具會列出找到的 Maya 和 `mayapy`、目前 Windows 工作階段的 Maya 程序，以及連接埠狀態。已有連線時，會回報實際的 Maya、API 和 Python 版本、指定外掛檔案的載入狀態，以及頂層 Python 模組是已載入、可由標準搜尋路徑找到、找不到或被 `sys.modules` 阻擋。診斷無需啟動 Maya、載入外掛或匯入指定模組。找到模組後，仍要在目標版本中測試實際匯入與載入。

用 `maya.api_help {"symbol":"MFnPlugin"}` 查已連線 Maya 的 Python API 2.0 類別說明和公開成員。要查特定方法，傳入 `{"symbol":"MFnPlugin.registerCommand"}`。可用 `module` 選擇 `OpenMayaAnim`、`OpenMayaRender` 或 `OpenMayaUI`，預設為 `OpenMaya`。工具會回傳 Maya 版本與對應的 Autodesk API 參考連結。查 `maya.cmds` 的旗標時，用 `maya.help`。

可以先用 `maya.validate_python {"python":"def initializePlugin(plugin):\n    pass"}` 檢查原始碼。工具在 RAH 的 Python 程序編譯原始碼，回傳 `valid`、`python_version`，以及錯誤訊息和起訖行列。這一步無需開啟 Maya。外掛的 API 相容性、載入與行為仍由目標版本的 `mayapy` 驗證。

1. 呼叫 `maya.plugin_guide {}` 取得 Python API 2.0 指令外掛範本，將 `python_source` 存成該工具回傳的檔名。已有外掛時，直接使用你要驗證的檔案。
2. 呼叫 `maya.plugin_guide {"topic":"standalone"}` 並儲存回傳的 `test_maya_plugin.py`。把測試中的指令、輸入與預期結果換成你的外掛行為。範本會用絕對路徑載入，核對載入來源，驗證指令註冊與實際回傳，再卸載外掛。
3. 用 `maya.locate` 查出各個目標版本的 `mayapy` 路徑，在獨立程序中各跑一次。每個版本都應有 `PASS Maya …` 且結束碼為 0。失敗時從 traceback 判斷是載入、註冊、行為或清理步驟出了問題。 [Autodesk standalone 文件](https://help.autodesk.com/cloudhelp/2023/ENU/Maya-Scripting/files/GUID-D457D6A0-1E7F-4ED2-B0B4-8B57153B563B.htm)

先把 `maya.locate` 回傳的目標版本 `mayapy` 路徑存到 PowerShell 變數 `$mayapy`，再執行下列命令。

```powershell
& $mayapy -B 'C:/work/test_maya_plugin.py' 'C:/work/rah_hello.py'
```

使用可丟棄的場景驗證 UI、視窗與 viewport 操作。把 `maya.plugin_guide {}` 回傳的 `test_python` 貼到 Script Editor 的 **Python** 分頁執行，先將範例路徑換成外掛的絕對路徑。若外掛支援 undo/redo，核對操作前、操作後、復原後與重做後的狀態。自訂節點應測試建立、設定輸入屬性及讀取輸出，卸載前刪除測試建立的節點。Windows 的 C++ `.mll` 請用對應 Maya 版本的 SDK 建置，並在每個目標版本用同樣的載入與行為檢查驗證。 [Autodesk loadPlugin 文件](https://help.autodesk.com/cloudhelp/2025/ENU/Maya-Tech-Docs/CommandsPython/loadPlugin.html)

排查時可用 `maya.plugin_status {}` 列出已載入的外掛，或用 `maya.plugin_status {"plugin":"C:/work/rah_hello.py"}` 查載入狀態、實際檔案、指令與節點類型。遇到 Python 相依模組載入問題，用 `maya.python_paths` 對照匯入來源。修改外掛後，先在測試場景卸載再載入，或以新的 `mayapy` 程序重跑。 [Autodesk pluginInfo 文件](https://help.autodesk.com/cloudhelp/2025/ENU/Maya-Tech-Docs/CommandsPython/pluginInfo.html)

## 驗證 RAH 的 Maya 工具

本目錄的整合測試使用獨立的 Maya standalone 場景與暫時的本機迴路連接埠，無需模型。把 `$mayapy` 設成 Maya 2023 或 2025 的 `mayapy` 路徑後，可分別執行下列命令。

```powershell
& $mayapy -B plugins/tools-maya/test_maya.py
```
