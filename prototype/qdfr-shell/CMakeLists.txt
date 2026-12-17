cmake_minimum_required(VERSION 3.21)

project(qdfr-shell-prototype VERSION 0.1 LANGUAGES CXX)

find_package(Qt6 6.8 REQUIRED COMPONENTS Core Gui Qml Quick)
find_package(Qt6GuiPrivate REQUIRED)

qt_standard_project_setup(REQUIRES 6.8)

qt_add_executable(qdfr-shell-prototype
    main.cpp
)

qt_add_resources(qdfr-shell-prototype "qml"
    PREFIX "/qdfr-shell"
    FILES Main.qml
)

target_compile_features(qdfr-shell-prototype PRIVATE cxx_std_20)
target_compile_options(qdfr-shell-prototype PRIVATE -Wall -Wextra -Wpedantic)
target_link_libraries(qdfr-shell-prototype PRIVATE
    Qt6::Core
    Qt6::Gui
    Qt6::GuiPrivate
    Qt6::Qml
    Qt6::Quick
)
