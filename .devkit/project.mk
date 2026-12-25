# Managed component registration.
DEVKIT_REGISTERED_APPS := api desktop web
DEVKIT_REGISTERED_PACKAGES := api-contract client editor
DEVKIT_DESKTOP_APPS := desktop
DEVKIT_PACKAGEABLE_PACKAGES := api-contract
setup-desktop: setup-node-workspace
check-desktop: check/packages/api-contract build/packages/api-contract check/packages/client build/packages/client
test-desktop: build/packages/api-contract build/packages/client
build-desktop: build/packages/api-contract build/packages/client
dev-desktop: build/packages/api-contract build/packages/client
package-desktop: build-desktop
setup-web: setup-node-workspace
check-web: check/packages/api-contract build/packages/api-contract check/packages/client build/packages/client
test-web: build/packages/api-contract build/packages/client
build-web: build/packages/api-contract build/packages/client
dev-web: build/packages/api-contract build/packages/client
setup/packages/api-contract: setup-node-workspace
package/packages/api-contract: build/packages/api-contract
setup/packages/client: setup-node-workspace
check/packages/client: check/packages/api-contract build/packages/api-contract check/packages/editor build/packages/editor
test/packages/client: build/packages/api-contract build/packages/editor
build/packages/client: build/packages/api-contract build/packages/editor
setup/packages/editor: setup-node-workspace
DEVKIT_EXPECTED_PLAN := 8915208800aee4367069fbf7867927665a6d0030854494280ef739a3c233858e
